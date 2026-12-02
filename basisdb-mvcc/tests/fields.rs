//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Field guards select a transaction branch without treating absence as null.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::ops::Bound;

use basisdb_mvcc::{Compare, CompareResult, Events, Op, PathSeg, Store, Target, Txn, Value};

/// Missing, malformed and out-of-bounds paths fail every value comparison,
/// while explicit null and valid list and map paths retain their typed values.
#[test]
fn field_compares_preserve_absence_and_select_one_branch() {
    let store = Store::new();
    let value = Value::Map(BTreeMap::from([
        (
            "account".to_owned(),
            Value::Map(BTreeMap::from([
                ("balance".to_owned(), Value::Int(25)),
                ("null".to_owned(), Value::Null),
            ])),
        ),
        ("items".to_owned(), Value::List(vec![Value::Int(10)])),
    ]));
    let key = b"a".to_vec();
    store
        .apply(
            1,
            Txn {
                success: vec![Op::Put { key: key.clone(), value: value.clone() }],
                ..Default::default()
            },
            Events::Skip,
        )
        .unwrap();
    let field =
        |name: &str| vec![PathSeg::Key("account".to_owned()), PathSeg::Key(name.to_owned())];
    let cases = [
        (field("balance"), Value::Int(10), CompareResult::Greater, true),
        (field("balance"), Value::Int(25), CompareResult::Equal, true),
        (field("null"), Value::Null, CompareResult::Equal, true),
        (field("missing"), Value::Null, CompareResult::Equal, false),
        (field("missing"), Value::Null, CompareResult::NotEqual, false),
        (field("missing"), Value::Int(0), CompareResult::Less, false),
        (field("missing"), Value::Int(0), CompareResult::Greater, false),
        (vec![PathSeg::Index(0)], Value::Null, CompareResult::Equal, false),
        (
            vec![PathSeg::Key("items".to_owned()), PathSeg::Index(0)],
            Value::Int(10),
            CompareResult::Equal,
            true,
        ),
        (
            vec![PathSeg::Key("items".to_owned()), PathSeg::Index(1)],
            Value::Null,
            CompareResult::Equal,
            false,
        ),
        (vec![], value, CompareResult::Equal, true),
    ];
    for (index, (path, value, result, expected)) in cases.into_iter().enumerate() {
        let marker = b"branch".to_vec();
        let outcome = store
            .apply(
                index as u64 + 2,
                Txn {
                    compares: vec![Compare {
                        keys: (Bound::Included(key.clone()), Bound::Included(key.clone())),
                        target: Target::Field { path, value },
                        result,
                    }],
                    success: vec![Op::Put { key: marker.clone(), value: Value::Bool(true) }],
                    failure: vec![Op::Put { key: marker.clone(), value: Value::Bool(false) }],
                },
                Events::Skip,
            )
            .unwrap();
        assert_eq!(outcome.succeeded, expected);
        assert_eq!(
            store.get(&marker, index as u64 + 2).unwrap().unwrap().record.value,
            Value::Bool(expected)
        );
    }
}
