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

use crate::json_update::JsonUpdate;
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
    /// Edit a JSON object and return the computed unsigned fields.
    JsonUpdate {
        key: Vec<u8>,
        update: JsonUpdate,
    },
    /// Also write a returned maximum into the bytes at a fixed offset.
    PutRefPatched {
        key: KeyRef,
        bytes: Vec<u8>,
        patch: ValuePatch,
    },
}

impl Op {
    /// The key whose previous value resolution needs.
    pub fn resolution_input(&self) -> Option<&Vec<u8>> {
        match self {
            Self::CounterAdd { key, .. } | Self::JsonUpdate { key, .. } => Some(key),
            _ => None,
        }
    }
}

/// Write eight big-endian bytes at `at` from an earlier JSON maximum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValuePatch {
    pub op: u32,
    pub at: u32,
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
    JsonUpdate { counter: u64, maximum: Option<u64> },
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
    #[error("A compare cannot order {stored} against {target}.")]
    Unordered { stored: &'static str, target: &'static str },
    #[error(
        "Operation {index} must reference an earlier compatible result in its branch (got {op})."
    )]
    InvalidReference { index: usize, op: u32 },
    #[error("Counter key {} must hold an eight-byte unsigned integer.", .key.escape_ascii())]
    InvalidCounter { key: Vec<u8> },
    #[error("Counter key {} would overflow.", .key.escape_ascii())]
    CounterOverflow { key: Vec<u8> },
    #[error("Key reference to operation {op} is outside the unsigned 64-bit range.")]
    ReferenceOverflow { op: u32 },
    #[error("Key reference at operation {index} has an invalid value offset.")]
    InvalidPatch { index: usize },
    #[error("Key {} does not hold the expected JSON object.", .key.escape_ascii())]
    InvalidJson { key: Vec<u8> },
    #[error("Key {} does not satisfy the JSON guard.", .key.escape_ascii())]
    JsonGuardFailed { key: Vec<u8> },
    #[error("The JSON update exceeds the value limit at key {}.", .key.escape_ascii())]
    JsonTooLarge { key: Vec<u8> },
}

impl Compare {
    /// `found` is a live key's mod revision and record. etcd's rule for a
    /// range with no live key: it compares as version, create and mod
    /// revision 0, and fails every value compare. A greater or less compare
    /// of values that `order` cannot order is refused.
    pub fn holds(&self, found: Option<(Version, &Record)>) -> Result<bool, Conflict> {
        let ordering = match (&self.target, found) {
            (Target::Value(_) | Target::Field { .. }, None) => return Ok(false),
            (Target::Field { path, value }, Some((_, record))) => {
                let Some(found) = record.value.get(path) else { return Ok(false) };
                order(found, value)
            }
            (Target::Value(expected), Some((_, record))) => order(&record.value, expected),
            (Target::Version(expected), found) => {
                Ok(found.map_or(0, |(_, record)| record.version).cmp(expected))
            }
            (Target::Create(expected), found) => {
                Ok(found.map_or(0, |(_, record)| record.create_revision).cmp(expected))
            }
            (Target::Mod(expected), found) => {
                Ok(found.map_or(0, |(revision, _)| revision).cmp(expected))
            }
        };
        match self.result {
            CompareResult::Equal => Ok(ordering.is_ok_and(Ordering::is_eq)),
            CompareResult::NotEqual => Ok(!ordering.is_ok_and(Ordering::is_eq)),
            CompareResult::Greater => Ok(ordering?.is_gt()),
            CompareResult::Less => Ok(ordering?.is_lt()),
        }
    }
}

/// How a stored value orders against a compare's target.
///
/// An `Int` and a `Float` order by numeric value, exactly: the integer is
/// never rounded to a float first, so integers past 2^53 keep their
/// precision. Either zero float equals the integer 0. A NaN keeps the place
/// `OrderedF64` gives it, below every number when its sign bit is set and
/// above every number otherwise. Two values of one variant order as `Value`
/// orders them. Values of any other two variants are unequal and have no
/// order, so ordering them is an error.
fn order(stored: &Value, target: &Value) -> Result<Ordering, Conflict> {
    match (stored, target) {
        (Value::Int(int), Value::Float(float)) => Ok(order_numbers(*int, float.get())),
        (Value::Float(float), Value::Int(int)) => Ok(order_numbers(*int, float.get()).reverse()),
        (Value::Float(a), Value::Float(b)) => Ok(order_floats(a.get(), b.get())),
        _ if std::mem::discriminant(stored) == std::mem::discriminant(target) => {
            Ok(stored.cmp(target))
        }
        _ => Err(Conflict::Unordered { stored: stored.kind(), target: target.kind() }),
    }
}

/// How two floats order as numbers, so -0 equals +0 as both equal Int 0.
/// A NaN keeps the total order: negative below every number, positive above.
fn order_floats(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or_else(|| a.total_cmp(&b))
}

/// How `int` orders against `float`, by exact numeric value.
fn order_numbers(int: i64, float: f64) -> Ordering {
    // 2^63, the least float above every i64.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if float.is_nan() {
        return if float.is_sign_negative() { Ordering::Greater } else { Ordering::Less };
    }
    if float >= LIMIT {
        return Ordering::Less;
    }
    if float < -LIMIT {
        return Ordering::Greater;
    }
    let whole = float.trunc();
    // `whole` is an integer in [-2^63, 2^63), so the cast is exact.
    #[allow(clippy::cast_possible_truncation)]
    let truncated = whole as i64;
    // Truncation keeps the sign, so the tie break never meets a pair of signed zeros.
    int.cmp(&truncated).then_with(|| whole.total_cmp(&float))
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
        let (Op::Put { key, .. }
        | Op::Atomic { key, .. }
        | Op::CounterAdd { key, .. }
        | Op::JsonUpdate { key, .. }) = op
        else {
            continue;
        };
        let deleted = deletes.iter().any(|keys| keys.contains(key));
        if deleted || !puts.insert(key.as_slice()) {
            return Err(Conflict::DuplicateKey { key: key.clone() });
        }
    }
    Ok(())
}

/// A reference must point at an earlier operation with the required result.
pub fn check_refs(ops: &[Op]) -> Result<(), Conflict> {
    for (index, op) in ops.iter().enumerate() {
        let key = match op {
            Op::PutRef { key, .. } => key,
            Op::PutRefPatched { key, bytes, patch } => {
                if !matches!(ops[..index].get(patch.op as usize),
                    Some(Op::JsonUpdate { update, .. }) if update.maximum.is_some())
                {
                    return Err(Conflict::InvalidReference { index, op: patch.op });
                }
                if !patch_fits(bytes, patch) {
                    return Err(Conflict::InvalidPatch { index });
                }
                key
            }
            _ => continue,
        };
        if !matches!(
            ops[..index].get(key.op as usize),
            Some(Op::CounterAdd { .. } | Op::JsonUpdate { .. })
        ) {
            return Err(Conflict::InvalidReference { index, op: key.op });
        }
    }
    Ok(())
}

fn patch_fits(bytes: &[u8], patch: &ValuePatch) -> bool {
    (patch.at as usize).checked_add(8).is_some_and(|end| end <= bytes.len())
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
        Op::JsonUpdate { key, update } => {
            let (value, counter, maximum) = update.apply(&key, current)?;
            Ok((Op::Put { key, value }, Some(Response::JsonUpdate { counter, maximum })))
        }
        Op::PutRef { key, value } => resolve_put(&key, value, replies),
        Op::PutRefPatched { key, mut bytes, patch } => {
            let Some(Some(Response::JsonUpdate { maximum: Some(maximum), .. })) =
                replies.get(patch.op as usize)
            else {
                return Err(Conflict::InvalidReference { index: replies.len(), op: patch.op });
            };
            if !patch_fits(&bytes, &patch) {
                return Err(Conflict::InvalidPatch { index: replies.len() });
            }
            let at = patch.at as usize;
            bytes[at..at + 8].copy_from_slice(&maximum.to_be_bytes());
            resolve_put(&key, Value::Bytes(bytes), replies)
        }
        op => Ok((op, None)),
    }
}

fn resolve_put(
    key: &KeyRef,
    value: Value,
    replies: &[Option<Response>],
) -> Result<(Op, Option<Response>), Conflict> {
    let total = match replies.get(key.op as usize) {
        Some(Some(Response::CounterAdd(total) | Response::JsonUpdate { counter: total, .. })) => {
            *total
        }
        _ => return Err(Conflict::InvalidReference { index: replies.len(), op: key.op }),
    };
    let total =
        total.checked_add_signed(key.offset).ok_or(Conflict::ReferenceOverflow { op: key.op })?;
    let key = key.encode(total);
    Ok((Op::Put { key: key.clone(), value }, Some(Response::PutRef(key))))
}

/// Ordinary transactions skip the resolution pass.
pub fn needs_resolution(ops: &[Op]) -> bool {
    ops.iter().any(|op| {
        matches!(
            op,
            Op::CounterAdd { .. }
                | Op::PutRef { .. }
                | Op::JsonUpdate { .. }
                | Op::PutRefPatched { .. }
        )
    })
}
