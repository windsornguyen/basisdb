//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Transactions in etcd's shape: compares choose a branch of operations.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::ops::{Bound, RangeBounds};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::mutation::Mutation;
use crate::store::{Event, Page, Record, Version};
use crate::value::Value;

/// The keys an operation or compare covers.
pub type KeyRange = (Bound<Vec<u8>>, Bound<Vec<u8>>);

/// If every compare holds, `success` runs, otherwise `failure`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Txn {
    pub compares: Vec<Compare>,
    pub success: Vec<Op>,
    pub failure: Vec<Op>,
}

/// A test of every live key in `keys` against `target`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compare {
    pub keys: KeyRange,
    pub target: Target,
    pub result: CompareResult,
}

/// The field a compare reads, and the value it compares the field with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    Version(u64),
    Create(Version),
    Mod(Version),
    Value(Value),
    /// Compare a selected document field, preserving absent fields.
    Field {
        path: Vec<crate::PathSeg>,
        value: Value,
    },
}

/// How the field must order against the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompareResult {
    Equal,
    NotEqual,
    Greater,
    Less,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    Put {
        key: Vec<u8>,
        value: Value,
    },
    DeleteRange {
        keys: KeyRange,
    },
    /// Write `mutation` of the key's value at this entry and `param`.
    Atomic {
        key: Vec<u8>,
        mutation: Mutation,
        param: Vec<u8>,
    },
    /// Read the live keys in `keys`, at most `limit` of them, seeing the
    /// earlier operations of the same transaction.
    Range {
        keys: KeyRange,
        limit: usize,
    },
}

/// The answer to one `Op`, in the same position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    Put,
    DeleteRange { deleted: u64 },
    Atomic,
    Range(Page),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxnOutcome {
    pub succeeded: bool,
    pub responses: Vec<Response>,
    /// Every put and delete the chosen branch wrote, in key order.
    pub events: Vec<Event>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Conflict {
    #[error("Version {version} does not exceed the store's last version {last}.")]
    VersionNotIncreasing { version: Version, last: Version },
    #[error("Key {} is written twice in one branch of the transaction.", .key.escape_ascii())]
    DuplicateKey { key: Vec<u8> },
    #[error("Key {} holds a document, and an atomic mutation needs bytes.", .key.escape_ascii())]
    NotBytes { key: Vec<u8> },
}

impl Compare {
    /// `found` is a live key's mod revision and record. etcd's rule for a
    /// range with no live key: it compares as version, create and mod
    /// revision 0, and fails every value compare.
    pub fn holds(&self, found: Option<(Version, &Record)>) -> bool {
        let ordering = match (&self.target, found) {
            (Target::Value(_) | Target::Field { .. }, None) => return false,
            (Target::Field { path, value }, Some((_, record))) => {
                let Some(found) = record.value.get(path) else { return false };
                found.cmp(value)
            }
            (Target::Value(expected), Some((_, record))) => record.value.cmp(expected),
            (Target::Version(expected), found) => {
                found.map_or(0, |(_, record)| record.version).cmp(expected)
            }
            (Target::Create(expected), found) => {
                found.map_or(0, |(_, record)| record.create_revision).cmp(expected)
            }
            (Target::Mod(expected), found) => {
                found.map_or(0, |(revision, _)| revision).cmp(expected)
            }
        };
        match self.result {
            CompareResult::Equal => ordering == Ordering::Equal,
            CompareResult::NotEqual => ordering != Ordering::Equal,
            CompareResult::Greater => ordering == Ordering::Greater,
            CompareResult::Less => ordering == Ordering::Less,
        }
    }
}

/// etcd's rule: a branch writes each key at most once, so one version holds
/// at most one entry per key and the branch's order cannot matter to writes.
pub fn check_writes(ops: &[Op]) -> Result<(), Conflict> {
    let deletes: Vec<&KeyRange> = ops
        .iter()
        .filter_map(|op| match op {
            Op::DeleteRange { keys } => Some(keys),
            _ => None,
        })
        .collect();
    let mut puts = HashSet::with_capacity(ops.len());
    for op in ops {
        let (Op::Put { key, .. } | Op::Atomic { key, .. }) = op else { continue };
        let deleted = deletes.iter().any(|keys| keys.contains(key));
        if deleted || !puts.insert(key.as_slice()) {
            return Err(Conflict::DuplicateKey { key: key.clone() });
        }
    }
    Ok(())
}
