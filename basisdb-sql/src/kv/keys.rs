//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Where SQL tables live in the keyspace.
//!
//! Everything sits under `sql/`, so one range holds a table, its rows and its
//! description, and one transaction can check and change them together:
//!
//! - `sql/c/<table>`: the table's description.
//! - `sql/r/<table>\0<key>`: one row, by its encoded primary key.
//!
//! Primary keys encode so byte order is value order.

use std::ops::Bound;

use basisdb_mvcc::{KeyRange, Value};

use crate::catalog::TableDesc;
use crate::rows::RowError;

const DESCRIPTORS: &[u8] = b"sql/c/";
const ROWS: &[u8] = b"sql/r/";
const INT: u8 = 0x01;
const TEXT: u8 = 0x02;

/// Every key SQL writes: `[sql/, sql0)`, since `0` follows `/`.
pub fn all() -> KeyRange {
    (Bound::Included(b"sql/".to_vec()), Bound::Excluded(b"sql0".to_vec()))
}

pub fn descriptor(table: &str) -> Vec<u8> {
    [DESCRIPTORS, table.as_bytes()].concat()
}

/// Exactly one key.
pub fn single(key: Vec<u8>) -> KeyRange {
    (Bound::Included(key.clone()), Bound::Included(key))
}

/// Every row key of `table`. A table name holds no NUL, so `\0` ends it.
pub fn rows(table: &str) -> KeyRange {
    let start = [ROWS, table.as_bytes(), &[0x00]].concat();
    let end = [ROWS, table.as_bytes(), &[0x01]].concat();
    (Bound::Included(start), Bound::Excluded(end))
}

/// The key of the row whose primary key is `key`.
///
/// Integers flip their sign bit and go big-endian. Text escapes NUL as
/// `00 FF` and ends with `00 01`, which sorts below any escaped byte.
pub fn row(table: &str, key: &Value) -> Result<Vec<u8>, RowError> {
    let mut out = [ROWS, table.as_bytes(), &[0x00]].concat();
    match key {
        Value::Int(n) => {
            out.push(INT);
            out.extend_from_slice(&(n.cast_unsigned() ^ (1 << 63)).to_be_bytes());
        }
        Value::Str(s) => {
            out.push(TEXT);
            for &byte in s.as_bytes() {
                out.push(byte);
                if byte == 0x00 {
                    out.push(0xFF);
                }
            }
            out.extend_from_slice(&[0x00, 0x01]);
        }
        other => return Err(RowError::Unsupported(format!("a primary key of {other:?}"))),
    }
    Ok(out)
}

/// A row as the store holds it: its columns in table order, as bytes.
pub fn encode_row(row: &[Value]) -> Result<Value, RowError> {
    postcard::to_stdvec(row).map(Value::Bytes).map_err(|e| RowError::Corrupt(e.to_string()))
}

pub fn decode_row(value: &Value) -> Result<Vec<Value>, RowError> {
    let Value::Bytes(bytes) = value else {
        return Err(RowError::Corrupt(format!("a row stored as {value:?}")));
    };
    postcard::from_bytes(bytes).map_err(|e| RowError::Corrupt(e.to_string()))
}

pub fn encode_descriptor(desc: &TableDesc) -> Result<Value, RowError> {
    postcard::to_stdvec(desc).map(Value::Bytes).map_err(|e| RowError::Corrupt(e.to_string()))
}

pub fn decode_descriptor(value: &Value) -> Result<TableDesc, RowError> {
    let Value::Bytes(bytes) = value else {
        return Err(RowError::Corrupt(format!("a table description stored as {value:?}")));
    };
    postcard::from_bytes(bytes).map_err(|e| RowError::Corrupt(e.to_string()))
}
