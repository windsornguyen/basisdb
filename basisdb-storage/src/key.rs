//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Stored keys (`spec/14-storage.md`, Keys).
//!
//! `stored = escape(user_key) || 0x00 0x00 || be64(u64::MAX - revision) || kind`.
//! Byte order of stored keys is user-key order, then revision descending,
//! then kind, so one forward seek finds a key's newest version at or below
//! a read.

use crate::Revision;
use crate::error::Corruption;

/// The bytes after the terminator: the inverted revision and the kind.
pub const SUFFIX: usize = 9;

/// The version kind, the last byte of a stored key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Intent = 0x01,
    Value = 0x02,
    Tombstone = 0x03,
    Delta = 0x04,
}

impl Kind {
    fn decode(byte: u8) -> Result<Kind, Corruption> {
        match byte {
            0x01 => Ok(Kind::Intent),
            0x02 => Ok(Kind::Value),
            0x03 => Ok(Kind::Tombstone),
            0x04 => Ok(Kind::Delta),
            other => Err(Corruption::Kind(other)),
        }
    }
}

/// The escaped user key and its terminator: the part filters index.
pub fn prefix(user_key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(user_key.len() + 2 + SUFFIX);
    for byte in user_key {
        out.push(*byte);
        if *byte == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

pub fn encode(user_key: &[u8], revision: Revision, kind: Kind) -> Vec<u8> {
    let mut out = prefix(user_key);
    out.extend_from_slice(&(u64::MAX - revision).to_be_bytes());
    out.push(kind as u8);
    out
}

/// The first stored key at or after which `user_key`'s newest version at
/// or below `at` sits.
pub fn seek(user_key: &[u8], at: Revision) -> Vec<u8> {
    let mut out = prefix(user_key);
    out.extend_from_slice(&(u64::MAX - at).to_be_bytes());
    out.push(0);
    out
}

/// A stored key split into its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded<'a> {
    /// The escaped user key with its terminator.
    pub prefix: &'a [u8],
    pub revision: Revision,
    pub kind: Kind,
}

pub fn decode(stored: &[u8]) -> Result<Decoded<'_>, Corruption> {
    let Some(split) = stored.len().checked_sub(SUFFIX) else {
        return Err(Corruption::Truncated { what: "stored key suffix" });
    };
    let (prefix, suffix) = stored.split_at(split);
    if !prefix.ends_with(&[0, 0]) {
        return Err(Corruption::Terminator);
    }
    let mut inverted = [0; 8];
    inverted.copy_from_slice(&suffix[..8]);
    let revision = u64::MAX - u64::from_be_bytes(inverted);
    Ok(Decoded { prefix, revision, kind: Kind::decode(suffix[8])? })
}

/// The user key an escaped prefix names.
pub fn user_key(prefix: &[u8]) -> Result<Vec<u8>, Corruption> {
    let Some(escaped) = prefix.strip_suffix(&[0, 0]) else {
        return Err(Corruption::Terminator);
    };
    let mut out = Vec::with_capacity(escaped.len());
    let mut bytes = escaped.iter();
    while let Some(byte) = bytes.next() {
        if *byte == 0 && bytes.next() != Some(&0xFF) {
            return Err(Corruption::Escape);
        }
        out.push(*byte);
    }
    Ok(out)
}
