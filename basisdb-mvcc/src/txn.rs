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
    /// Add to an exact eight-byte little-endian counter, treating absence as zero.
    CounterAdd {
        key: Vec<u8>,
        delta: u64,
    },
    /// Put at prefix followed by an order-preserving unsigned integer.
    PutRef {
        key: KeyRef,
        value: Value,
    },
}

/// A checked offset from an earlier counter result in the same branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRef {
    pub prefix: Vec<u8>,
    pub op: u32,
    pub offset: i64,
}

impl KeyRef {
    /// Encode a key using a fixed-width big-endian sequence suffix.
    pub fn encode(&self, sequence: u64) -> Vec<u8> {
        let mut key = Vec::with_capacity(self.prefix.len() + 8);
        key.extend_from_slice(&self.prefix);
        key.extend_from_slice(&sequence.to_be_bytes());
        key
    }
}

/// The answer to one `Op`, in the same position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    Put,
    DeleteRange { deleted: u64 },
    Atomic,
    Range(Page),
    CounterAdd(u64),
    PutRef(Vec<u8>),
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
    #[error("Operation {index} must reference an earlier counter add in its branch (got {op}).")]
    InvalidReference { index: usize, op: u32 },
    #[error("Counter key {} must hold an eight-byte unsigned integer.", .key.escape_ascii())]
    InvalidCounter { key: Vec<u8> },
    #[error("Counter key {} would overflow.", .key.escape_ascii())]
    CounterOverflow { key: Vec<u8> },
    #[error("Key reference to operation {op} is outside the unsigned 64-bit range.")]
    ReferenceOverflow { op: u32 },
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
        let (Op::Put { key, .. } | Op::Atomic { key, .. } | Op::CounterAdd { key, .. }) = op else {
            continue;
        };
        let deleted = deletes.iter().any(|keys| keys.contains(key));
        if deleted || !puts.insert(key.as_slice()) {
            return Err(Conflict::DuplicateKey { key: key.clone() });
        }
    }
    Ok(())
}

/// References are local to one branch and point directly at a prior counter add.
pub fn check_refs(ops: &[Op]) -> Result<(), Conflict> {
    for (index, op) in ops.iter().enumerate() {
        let Op::PutRef { key, .. } = op else { continue };
        if key.op as usize >= index
            || !matches!(ops.get(key.op as usize), Some(Op::CounterAdd { .. }))
        {
            return Err(Conflict::InvalidReference { index, op: key.op });
        }
    }
    Ok(())
}

/// Resolve a counter or generated put to an ordinary put before any writes.
pub fn resolve_op(
    op: Op,
    current: Option<&Value>,
    replies: &[Option<Response>],
) -> Result<(Op, Option<Response>), Conflict> {
    match op {
        Op::CounterAdd { key, delta } => {
            let base = match current {
                None => 0,
                Some(Value::Bytes(bytes)) if let Ok(bytes) = bytes.as_slice().try_into() => {
                    u64::from_le_bytes(bytes)
                }
                Some(_) => return Err(Conflict::InvalidCounter { key }),
            };
            let Some(total) = base.checked_add(delta) else {
                return Err(Conflict::CounterOverflow { key });
            };
            let value = Value::Bytes(total.to_le_bytes().to_vec());
            Ok((Op::Put { key, value }, Some(Response::CounterAdd(total))))
        }
        Op::PutRef { key, value } => {
            let Some(Some(Response::CounterAdd(total))) = replies.get(key.op as usize) else {
                return Err(Conflict::InvalidReference { index: replies.len(), op: key.op });
            };
            let total = total
                .checked_add_signed(key.offset)
                .ok_or(Conflict::ReferenceOverflow { op: key.op })?;
            let key = key.encode(total);
            Ok((Op::Put { key: key.clone(), value }, Some(Response::PutRef(key))))
        }
        op => Ok((op, None)),
    }
}

/// Ordinary transactions skip the resolution pass.
pub fn needs_resolution(ops: &[Op]) -> bool {
    ops.iter().any(|op| matches!(op, Op::CounterAdd { .. } | Op::PutRef { .. }))
}
