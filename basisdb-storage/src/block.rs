//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Data blocks: stored keys and values, each key sharing a prefix with the
//! one before it, sealed with a CRC-32 trailer.

use crate::codec::{Reader, put_varint};
use crate::error::Corruption;

/// Bytes of the CRC-32 trailer every block and metadata section ends with.
pub(crate) const TRAILER: usize = 4;

/// Append the CRC-32 of `bytes[from..]`.
pub(crate) fn seal(bytes: &mut Vec<u8>, from: usize) {
    let crc = crc32fast::hash(&bytes[from..]);
    bytes.extend_from_slice(&crc.to_be_bytes());
}

/// The contents of a sealed section, once its trailer matches.
pub(crate) fn unseal(sealed: &[u8]) -> Result<&[u8], Corruption> {
    let Some(split) = sealed.len().checked_sub(TRAILER) else {
        return Err(Corruption::Truncated { what: "checksum trailer" });
    };
    let (body, trailer) = sealed.split_at(split);
    let mut raw = [0; TRAILER];
    raw.copy_from_slice(trailer);
    let expected = u32::from_be_bytes(raw);
    let found = crc32fast::hash(body);
    if found != expected {
        return Err(Corruption::Checksum { expected, found });
    }
    Ok(body)
}

/// A block being written.
#[derive(Debug, Default)]
pub(crate) struct BlockBuilder {
    bytes: Vec<u8>,
    last: Vec<u8>,
}

impl BlockBuilder {
    pub(crate) fn add(&mut self, stored: &[u8], value: &[u8]) {
        let shared = stored.iter().zip(&self.last).take_while(|(a, b)| a == b).count();
        put_varint(&mut self.bytes, shared as u64);
        put_varint(&mut self.bytes, (stored.len() - shared) as u64);
        put_varint(&mut self.bytes, value.len() as u64);
        self.bytes.extend_from_slice(&stored[shared..]);
        self.bytes.extend_from_slice(value);
        self.last.clear();
        self.last.extend_from_slice(stored);
    }

    pub(crate) fn len(&self) -> usize {
        self.bytes.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub(crate) fn last(&self) -> &[u8] {
        &self.last
    }

    /// The sealed block, leaving the builder empty.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        let mut bytes = std::mem::take(&mut self.bytes);
        self.last.clear();
        seal(&mut bytes, 0);
        bytes
    }
}

/// The two vector headers each decoded entry holds.
const ENTRY_OVERHEAD: usize = 2 * size_of::<Vec<u8>>();

/// A decoded block: its entries in stored-key order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Block {
    pub(crate) entries: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Block {
    pub(crate) fn decode(sealed: &[u8]) -> Result<Block, Corruption> {
        let mut reader = Reader::new(unseal(sealed)?);
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        while !reader.is_empty() {
            let shared = reader.length()?;
            let unshared = reader.length()?;
            let value_len = reader.length()?;
            let previous = entries.last().map_or(&[][..], |(key, _)| key.as_slice());
            let Some(head) = previous.get(..shared) else {
                return Err(Corruption::Truncated { what: "shared key prefix" });
            };
            let mut stored = head.to_vec();
            stored.extend_from_slice(reader.take(unshared, "block key")?);
            let value = reader.take(value_len, "block value")?.to_vec();
            entries.push((stored, value));
        }
        Ok(Block { entries })
    }

    /// Bytes the decoded block occupies, which the cache budgets.
    pub(crate) fn measure(&self) -> u64 {
        let bytes: usize =
            self.entries.iter().map(|(key, value)| key.len() + value.len() + ENTRY_OVERHEAD).sum();
        bytes as u64
    }

    /// The index of the first entry at or after `stored`.
    pub(crate) fn seek(&self, stored: &[u8]) -> usize {
        self.entries.partition_point(|(key, _)| key.as_slice() < stored)
    }
}
