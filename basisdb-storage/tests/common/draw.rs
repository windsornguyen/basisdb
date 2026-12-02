//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Generators of transactions over a few keys that collide often.

use std::ops::Bound;

use basisdb_mvcc::{
    Compare, CompareResult, KeyRange, MAX_VALUE_BYTES, Mutation, Op, OrderedF64, Target, Txn,
    Value, Version,
};
use hegel::TestCase;
use hegel::generators as gs;

/// Keys with zero and 0xFF bytes, some prefixes of others, so escaping and
/// the terminator decide their order.
pub const KEYS: [&[u8]; 8] = [b"", b"k", b"k\0", b"k\0\0", b"k\x01", b"k\xff", b"k\xff\0", b"l"];

pub fn index(tc: &TestCase, max: usize) -> usize {
    tc.draw(gs::integers::<usize>().min_value(0).max_value(max))
}

pub fn key(tc: &TestCase) -> Vec<u8> {
    KEYS[index(tc, KEYS.len() - 1)].to_vec()
}

pub fn version(tc: &TestCase, min: Version, max: Version) -> Version {
    tc.draw(gs::integers::<Version>().min_value(min).max_value(max))
}

/// Few distinct values, so value compares sometimes hold, and sometimes a
/// value near the size limit, so an append can stop fitting.
pub fn value(tc: &TestCase) -> Value {
    match index(tc, 6) {
        0 => Value::Null,
        1 => Value::Int(tc.draw(gs::integers::<i64>().min_value(-1).max_value(1))),
        2 => Value::Bytes(vec![u8::try_from(index(tc, 1)).unwrap_or(0)]),
        3 => Value::Float(OrderedF64::new([-0.0, 0.0, f64::NAN][index(tc, 2)])),
        4 => Value::Bytes(vec![7; MAX_VALUE_BYTES - index(tc, 8)]),
        5 => Value::Map(std::collections::BTreeMap::from([(
            "account".to_owned(),
            Value::Map(std::collections::BTreeMap::from([(
                "balance".to_owned(),
                Value::Int(version(tc, 0, 20).cast_signed()),
            )])),
        )])),
        _ => Value::List(vec![Value::Str("x".to_owned())]),
    }
}

/// Mostly one key, sometimes a span that may be empty or inverted.
pub fn range(tc: &TestCase) -> KeyRange {
    let low = key(tc);
    if index(tc, 2) == 0 {
        return (Bound::Included(low.clone()), Bound::Included(low));
    }
    let high = key(tc);
    match index(tc, 3) {
        0 => (Bound::Included(low), Bound::Excluded(high)),
        1 => (Bound::Excluded(low), Bound::Included(high)),
        2 => (Bound::Included(low), Bound::Unbounded),
        _ => (Bound::Unbounded, Bound::Unbounded),
    }
}

pub fn limit(tc: &TestCase) -> usize {
    match index(tc, 3) {
        3 => usize::MAX,
        limit => limit,
    }
}

pub fn atomic(tc: &TestCase) -> Op {
    let mutation =
        [Mutation::Add, Mutation::Max, Mutation::Min, Mutation::AppendIfFits][index(tc, 3)];
    // Three widths, so some deltas fold and some do not.
    let len = [1, 2, 8][index(tc, 2)];
    let param = (0..len).map(|_| tc.draw(gs::integers::<u8>())).collect();
    Op::Atomic { key: key(tc), mutation, param }
}

fn op(tc: &TestCase) -> Op {
    match index(tc, 11) {
        0..=3 => Op::Put { key: key(tc), value: value(tc) },
        4..=7 => atomic(tc),
        8 | 9 => Op::DeleteRange { keys: range(tc) },
        _ => Op::Range { keys: range(tc), limit: limit(tc) },
    }
}

fn result(tc: &TestCase) -> CompareResult {
    [CompareResult::Equal, CompareResult::NotEqual, CompareResult::Greater, CompareResult::Less]
        [index(tc, 3)]
}

fn compare(tc: &TestCase, last: Version) -> Compare {
    let target = match index(tc, 3) {
        0 => Target::Version(version(tc, 0, 3)),
        1 => Target::Create(version(tc, 0, last + 1)),
        2 => Target::Mod(version(tc, 0, last + 1)),
        _ => Target::Value(value(tc)),
    };
    let target = if tc.draw(gs::booleans()) {
        Target::Field {
            path: vec![
                basisdb_mvcc::PathSeg::Key("account".to_owned()),
                basisdb_mvcc::PathSeg::Key("balance".to_owned()),
            ],
            value: value(tc),
        }
    } else {
        target
    };
    Compare { keys: range(tc), target, result: result(tc) }
}

pub fn txn(tc: &TestCase, last: Version) -> Txn {
    Txn {
        compares: (0..index(tc, 2)).map(|_| compare(tc, last)).collect(),
        success: (0..index(tc, 3)).map(|_| op(tc)).collect(),
        failure: (0..index(tc, 2)).map(|_| op(tc)).collect(),
    }
}
