//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Shredding and storage lose nothing: for sampled rows, the leaves read back
//! from segment files equal the leaves of the original document.
//!
//! A leaf is a path and a typed scalar, or the JSON text of an array. JSON
//! nulls and empty objects have no leaves, so they are the only things the
//! columns may drop. The corpus spans several segments so row offsets and
//! per-segment dictionaries are exercised.

#![allow(clippy::expect_used, reason = "a failed expectation is a failed test")]

mod common;

use std::collections::BTreeSet;

use arrow_array::cast::AsArray;
use arrow_array::types::{Float64Type, Int32Type, Int64Type};
use arrow_array::{Array, ArrayRef};
use arrow_schema::DataType;
use serde_json::Value;

use basisdb_columnar::segment::{InvalidLines, ScalarType, Segment};
use basisdb_columnar::store::{read_segment, write_segment};

const SEGMENTS: usize = 3;
const SAMPLED_ROWS: usize = 10_000;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Leaf {
    Bool(bool),
    Int(i64),
    Float(u64),
    Str(String),
    Json(String),
}

type Leaves = BTreeSet<(Vec<String>, Leaf)>;

fn document_leaves(value: &Value, path: &mut Vec<String>, leaves: &mut Leaves) {
    let leaf = match value {
        Value::Null => return,
        Value::Object(object) => {
            for (key, child) in object {
                path.push(key.clone());
                document_leaves(child, path, leaves);
                path.pop();
            }
            return;
        }
        Value::Bool(value) => Leaf::Bool(*value),
        Value::Number(number) => match number.as_i64() {
            Some(value) => Leaf::Int(value),
            None => Leaf::Float(number.as_f64().expect("a finite number").to_bits()),
        },
        Value::String(value) => Leaf::Str(value.clone()),
        Value::Array(_) => Leaf::Json(value.to_string()),
    };
    leaves.insert((path.clone(), leaf));
}

fn text(array: &ArrayRef, row: usize) -> String {
    match array.data_type() {
        DataType::Dictionary(_, _) => {
            let dictionary = array.as_dictionary::<Int32Type>();
            let key = usize::try_from(dictionary.keys().value(row)).expect("a nonnegative key");
            dictionary.values().as_string::<i32>().value(key).to_owned()
        }
        _ => array.as_string::<i32>().value(row).to_owned(),
    }
}

/// An array's JSON text as `serde_json` writes it, so arrays compare as JSON
/// values whatever key order and number formatting the shredder's parser
/// keeps.
fn canonical(text: &str) -> String {
    serde_json::from_str::<Value>(text).expect("the shredder stores valid JSON").to_string()
}

fn segment_leaves(segment: &Segment, row: usize) -> Leaves {
    let mut leaves = Leaves::new();
    for column in segment.columns() {
        let array = &column.array;
        if array.is_null(row) {
            continue;
        }
        let leaf = match column.ty {
            ScalarType::Bool => Leaf::Bool(array.as_boolean().value(row)),
            ScalarType::Int => Leaf::Int(array.as_primitive::<Int64Type>().value(row)),
            ScalarType::Float => {
                Leaf::Float(array.as_primitive::<Float64Type>().value(row).to_bits())
            }
            ScalarType::Str => Leaf::Str(text(array, row)),
            ScalarType::Json => Leaf::Json(canonical(&text(array, row))),
        };
        leaves.insert((column.path.clone(), leaf));
    }
    leaves
}

#[test]
fn round_trips_every_leaf() {
    let lines = common::corpus();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let chunk = lines.len().div_ceil(SEGMENTS);
    let stride = (lines.len() / SAMPLED_ROWS).max(1);
    let mut checked = 0;
    let mut dictionaries = 0;
    for (index, chunk_lines) in lines.chunks(chunk).enumerate() {
        let first_line = index * chunk + 1;
        let built = Segment::build(chunk_lines, first_line, InvalidLines::Reject).expect("shreds");
        assert_eq!(built.skipped, 0);
        let file = dir.path().join(format!("segment-{index:06}.arrow"));
        write_segment(&built.segment, &file).expect("writes");
        let read = read_segment(&file, None).expect("reads");
        assert_eq!(read.rows(), chunk_lines.len());
        dictionaries += read
            .columns()
            .iter()
            .filter(|column| matches!(column.array.data_type(), DataType::Dictionary(_, _)))
            .count();
        for row in
            (0..chunk_lines.len()).filter(|row| (first_line - 1 + row).is_multiple_of(stride))
        {
            let document: Value = serde_json::from_str(&chunk_lines[row]).expect("JSON");
            let mut expected = Leaves::new();
            document_leaves(&document, &mut Vec::new(), &mut expected);
            assert_eq!(segment_leaves(&built.segment, row), expected, "line {}", first_line + row);
            assert_eq!(segment_leaves(&read, row), expected, "line {} from disk", first_line + row);
            checked += 1;
        }
    }
    assert!(checked >= SAMPLED_ROWS, "checked {checked} rows");
    assert!(dictionaries > 0, "low-cardinality strings become dictionaries");
}
