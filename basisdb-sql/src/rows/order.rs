//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! `ORDER BY`: a stable sort, with nulls placed by each key's own rule rather
//! than by direction.

use std::cmp::Ordering;

use basisdb_mvcc::Value;

use crate::logical::SortKey;

pub(super) fn sort(rows: &mut [Vec<Value>], keys: &[SortKey]) {
    rows.sort_by(|a, b| {
        keys.iter()
            .map(|key| compare(&a[key.column], &b[key.column], key))
            .find(|ordering| *ordering != Ordering::Equal)
            .unwrap_or(Ordering::Equal)
    });
}

fn compare(a: &Value, b: &Value, key: &SortKey) -> Ordering {
    let null_side = if key.nulls_first { Ordering::Less } else { Ordering::Greater };
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => null_side,
        (_, Value::Null) => null_side.reverse(),
        (a, b) if key.desc => b.cmp(a),
        (a, b) => a.cmp(b),
    }
}
