//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Row keys sort as their primary keys do.
#![allow(clippy::expect_used)]

use basisdb_mvcc::Value;
use basisdb_sql::kv::keys;
use hegel::TestCase;
use hegel::generators as gs;

/// Invariant: for two primary keys of one type, their row keys compare as
/// the values do, so a range scan returns rows in primary key order.
/// Witness: pairs of any i64, and of any string, NULs included.
#[hegel::test]
fn row_keys_sort_as_values(tc: TestCase) {
    let (a, b) = if tc.draw(gs::booleans()) {
        (Value::Int(tc.draw(gs::integers::<i64>())), Value::Int(tc.draw(gs::integers::<i64>())))
    } else {
        (Value::Str(tc.draw(gs::text())), Value::Str(tc.draw(gs::text())))
    };
    let (ka, kb) = (keys::row("t", &a).expect("a key"), keys::row("t", &b).expect("a key"));
    assert_eq!(ka.cmp(&kb), a.cmp(&b), "{a:?} and {b:?}");
}
