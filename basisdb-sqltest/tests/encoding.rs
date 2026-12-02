//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Row keys sort as their primary keys do.
#![allow(clippy::expect_used, clippy::panic)]

use basisdb_mvcc::Value;
use basisdb_sql::catalog::{ColumnDesc, TableDesc};
use basisdb_sql::kv::keys;
use basisdb_sql::logical::LType;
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

/// Property: SQL stores rows as typed maps.
/// Invariant: a row and its table's description store as maps that any
/// dialect reads field by field, never as bytes, and decode back unchanged.
/// Witness: tables of one to six int, text and bool columns, and rows of any
/// values of those types with NULLs in nullable columns.
#[hegel::test]
fn rows_store_as_typed_maps(tc: TestCase) {
    let width = tc.draw(gs::integers::<usize>().min_value(1).max_value(6));
    let types = [LType::Int, LType::Text, LType::Bool];
    let columns: Vec<ColumnDesc> = (0..width)
        .map(|index| ColumnDesc {
            name: format!("c{index}"),
            ty: types[tc.draw(gs::integers::<usize>().min_value(0).max_value(2))],
            not_null: tc.draw(gs::booleans()),
        })
        .collect();
    let primary_key = tc.draw(gs::integers::<usize>().min_value(0).max_value(width - 1));
    let desc = TableDesc { name: "t".to_owned(), columns, primary_key };
    let row: Vec<Value> = desc
        .columns
        .iter()
        .map(|column| {
            if !column.not_null && tc.draw(gs::booleans()) {
                return Value::Null;
            }
            match column.ty {
                LType::Int => Value::Int(tc.draw(gs::integers::<i64>())),
                LType::Text => Value::Str(tc.draw(gs::text())),
                _ => Value::Bool(tc.draw(gs::booleans())),
            }
        })
        .collect();

    let stored = keys::encode_row(&desc, &row);
    let Value::Map(fields) = &stored else { panic!("a row stored as {stored:?}") };
    for (column, value) in desc.columns.iter().zip(&row) {
        assert_eq!(fields.get(&column.name), Some(value), "column {}", column.name);
    }
    assert_eq!(keys::decode_row(&desc, &stored).expect("a row"), row);

    let described = keys::encode_descriptor(&desc).expect("a description");
    assert!(matches!(described, Value::Map(_)), "a description stored as {described:?}");
    assert_eq!(keys::decode_descriptor(&described).expect("a description"), desc);
}

/// Invariant: a column added after a row was written reads as NULL in it.
/// Witness: a two-column row decoded under a three-column description.
#[test]
fn a_missing_column_reads_as_null() {
    let column = |name: &str| ColumnDesc { name: name.to_owned(), ty: LType::Int, not_null: false };
    let old =
        TableDesc { name: "t".to_owned(), columns: vec![column("a"), column("b")], primary_key: 0 };
    let stored = keys::encode_row(&old, &[Value::Int(1), Value::Int(2)]);
    let mut new = old.clone();
    new.columns.push(column("c"));
    let row = keys::decode_row(&new, &stored).expect("a row");
    assert_eq!(row, vec![Value::Int(1), Value::Int(2), Value::Null]);
}
