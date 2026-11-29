//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Group keys as bytes, and a hash table that stores them without a heap
//! allocation per group.
//!
//! A key is its parts encoded one after another: a tag byte, then the
//! value's bytes, with strings prefixed by their length. Every part delimits
//! itself, so two keys of one plan are equal exactly when their bytes are,
//! and a shorter key padded with zeros never equals a longer one.
//!
//! `GroupTable` keeps every key in one arena and maps hashes to group ids.
//! Tables by key length, after `ClickHouse`'s `StringHashMap` and SAHA (Zheng
//! et al., Applied Sciences 2020), with keys of up to 8, 16 and 24 bytes
//! inline, measured no faster on `JSONBench` at 10M: the short keys there are
//! dictionary keys with a few dozen groups per morsel, and Q4 and Q5's `did`
//! keys are 41 bytes.

use foldhash::fast::FixedState;
use hashbrown::HashTable;

use crate::exec::group::{KeyPart, OwnedPart};
use crate::plan::Scalar;

const NULL: u8 = 0;
const FALSE: u8 = 1;
const TRUE: u8 = 2;
const INT: u8 = 3;
const FLOAT: u8 = 4;
const STR: u8 = 5;
const DICT: u8 = 6;

/// Fixed, so a key hashes the same in every morsel and lands in the same
/// merge partition.
const SEED: u64 = 0x9e37_79b9_7f4a_7c15;

pub(crate) fn key_hasher() -> FixedState {
    FixedState::with_seed(SEED)
}

pub(crate) fn encode(part: KeyPart<'_>, out: &mut Vec<u8>) {
    match part {
        KeyPart::Null => out.push(NULL),
        KeyPart::Bool(false) => out.push(FALSE),
        KeyPart::Bool(true) => out.push(TRUE),
        KeyPart::Int(value) => {
            out.push(INT);
            out.extend_from_slice(&value.to_le_bytes());
        }
        KeyPart::Float(bits) => {
            out.push(FLOAT);
            out.extend_from_slice(&bits.to_le_bytes());
        }
        KeyPart::Str(value) => encode_str(value, out),
        KeyPart::Dict(key) => {
            out.push(DICT);
            out.extend_from_slice(&key.to_le_bytes());
        }
    }
}

fn encode_str(value: &str, out: &mut Vec<u8>) {
    out.push(STR);
    out.extend_from_slice(&value.len().to_le_bytes());
    out.extend_from_slice(value.as_bytes());
}

/// One decoded part: a value, or a dictionary key still to resolve.
enum Part<'a> {
    Owned(OwnedPart),
    Str(&'a str),
    Dict(i32),
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
    let (head, rest) = bytes.split_first_chunk::<N>()?;
    *bytes = rest;
    Some(*head)
}

/// Splits a key this module encoded into its parts.
fn parts(mut bytes: &[u8]) -> impl Iterator<Item = Part<'_>> {
    std::iter::from_fn(move || {
        let [tag] = take::<1>(&mut bytes)?;
        Some(match tag {
            NULL => Part::Owned(OwnedPart::Null),
            FALSE => Part::Owned(OwnedPart::Bool(false)),
            TRUE => Part::Owned(OwnedPart::Bool(true)),
            INT => Part::Owned(OwnedPart::Int(i64::from_le_bytes(take(&mut bytes)?))),
            FLOAT => Part::Owned(OwnedPart::Float(u64::from_le_bytes(take(&mut bytes)?))),
            STR => {
                let length = usize::from_le_bytes(take(&mut bytes)?);
                let (text, rest) = bytes.split_at_checked(length)?;
                bytes = rest;
                Part::Str(std::str::from_utf8(text).ok()?)
            }
            DICT => Part::Dict(i32::from_le_bytes(take(&mut bytes)?)),
            _ => return None,
        })
    })
}

/// Re-encodes a morsel key with each dictionary key replaced by its string,
/// so keys from segments with different dictionaries compare as values.
pub(crate) fn resolve(
    key: &[u8],
    dictionaries: &[Option<&arrow_array::StringArray>],
    out: &mut Vec<u8>,
) {
    for (part, dictionary) in parts(key).zip(dictionaries) {
        match part {
            Part::Owned(part) => encode_owned(&part, out),
            Part::Str(value) => encode_str(value, out),
            Part::Dict(key) => match dictionary {
                Some(dictionary) => encode_str(crate::exec::group::resolve(dictionary, key), out),
                None => out.push(NULL),
            },
        }
    }
}

fn encode_owned(part: &OwnedPart, out: &mut Vec<u8>) {
    match part {
        OwnedPart::Null => out.push(NULL),
        OwnedPart::Bool(value) => out.push(if *value { TRUE } else { FALSE }),
        OwnedPart::Int(value) => encode(KeyPart::Int(*value), out),
        OwnedPart::Float(bits) => encode(KeyPart::Float(*bits), out),
    }
}

/// Decodes a resolved key into its values.
pub(crate) fn decode(key: &[u8]) -> Vec<Scalar> {
    parts(key)
        .map(|part| match part {
            Part::Owned(part) => part.into_scalar(),
            Part::Str(value) => Scalar::Str(value.to_owned()),
            Part::Dict(_) => unreachable!("decoded keys are resolved"),
        })
        .collect()
}

/// Where one group's key bytes sit in an arena, with the key's hash.
#[derive(Clone, Copy)]
pub(crate) struct KeyRef {
    pub(crate) hash: u64,
    offset: usize,
    length: usize,
}

impl KeyRef {
    pub(crate) fn new(hash: u64, offset: usize, length: usize) -> Self {
        Self { hash, offset, length }
    }

    pub(crate) fn bytes(self, arena: &[u8]) -> &[u8] {
        &arena[self.offset..self.offset + self.length]
    }
}

/// Maps encoded keys to dense group ids. Every key's bytes are kept in one
/// arena, in group order, so a table's groups can be listed and moved.
#[derive(Default)]
pub(crate) struct GroupTable {
    arena: Vec<u8>,
    keys: Vec<KeyRef>,
    groups: HashTable<usize>,
}

impl GroupTable {
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    pub(crate) fn key(&self, group: usize) -> &[u8] {
        self.keys[group].bytes(&self.arena)
    }

    pub(crate) fn arena_len(&self) -> usize {
        self.arena.len()
    }

    /// The group id of `key`, and whether this call created it. Growing the
    /// table rehashes only existing groups, whose hashes are in `keys`.
    pub(crate) fn find_or_insert(&mut self, key: &[u8], hash: u64) -> (usize, bool) {
        let (arena, keys) = (&self.arena, &self.keys);
        if let Some(&group) = self.groups.find(hash, |&group| keys[group].bytes(arena) == key) {
            return (group, false);
        }
        let group = self.keys.len();
        self.groups.insert_unique(hash, group, |&existing| keys[existing].hash);
        self.keys.push(KeyRef::new(hash, self.arena.len(), key.len()));
        self.arena.extend_from_slice(key);
        (group, true)
    }
}
