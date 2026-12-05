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

use std::collections::BTreeMap;
use std::ops::Bound;

use basisdb_mvcc::{KeyRange, Value};

use crate::catalog::{ColumnDesc, TableDesc};
use crate::logical::LType;
use crate::rows::RowError;

const DESCRIPTORS: &[u8] = b"sql/c/";
const ROWS: &[u8] = b"sql/r/";
const INT: u8 = 0x01;
const TEXT: u8 = 0x02;

/// Every key SQL writes: `[sql/, sql0)`, since `0` follows `/`.
pub fn all() -> KeyRange {
    (Bound::Included(b"sql/".to_vec()), Bound::Excluded(b"sql0".to_vec()))
}

/// Every table description, in name order.
pub(crate) fn descriptors() -> KeyRange {
    (Bound::Included(DESCRIPTORS.to_vec()), Bound::Excluded(b"sql/c0".to_vec()))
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

/// A row as the store holds it: a map from column name to value, so every
/// dialect reads it field by field.
pub fn encode_row(desc: &TableDesc, row: &[Value]) -> Value {
    let fields =
        desc.columns.iter().zip(row).map(|(column, value)| (column.name.clone(), value.clone()));
    Value::Map(fields.collect())
}

/// A stored row's values in table order. A column the map lacks was added
/// after the row was written, so it reads as NULL.
pub fn decode_row(desc: &TableDesc, value: &Value) -> Result<Vec<Value>, RowError> {
    let Value::Map(fields) = value else {
        return Err(RowError::Corrupt(format!("a row stored as {value:?}")));
    };
    let row =
        desc.columns.iter().map(|column| fields.get(&column.name).cloned().unwrap_or(Value::Null));
    Ok(row.collect())
}

/// A table's description as a map, so the catalog is data every dialect and
/// tool can read.
pub fn encode_descriptor(desc: &TableDesc) -> Result<Value, RowError> {
    let primary_key = desc.columns.get(desc.primary_key).ok_or_else(|| {
        RowError::Corrupt(format!("{} has no column {}", desc.name, desc.primary_key))
    })?;
    let columns = desc.columns.iter().map(|column| {
        Value::Map(BTreeMap::from([
            (NAME.to_owned(), Value::Str(column.name.clone())),
            (TYPE.to_owned(), Value::Str(column.ty.to_string())),
            (NOT_NULL.to_owned(), Value::Bool(column.not_null)),
        ]))
    });
    Ok(Value::Map(BTreeMap::from([
        (NAME.to_owned(), Value::Str(desc.name.clone())),
        (PRIMARY_KEY.to_owned(), Value::Str(primary_key.name.clone())),
        (COLUMNS.to_owned(), Value::List(columns.collect())),
    ])))
}

pub fn decode_descriptor(value: &Value) -> Result<TableDesc, RowError> {
    let name = text(value, NAME)?;
    let Some(Value::List(entries)) = field(value, COLUMNS) else {
        return Err(RowError::Corrupt(format!("the description of {name} lists no columns")));
    };
    let mut columns = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(&Value::Bool(not_null)) = field(entry, NOT_NULL) else {
            return Err(RowError::Corrupt(format!("a column of {name} has no nullability")));
        };
        columns.push(ColumnDesc {
            name: text(entry, NAME)?,
            ty: ltype(&text(entry, TYPE)?)?,
            not_null,
        });
    }
    let key = text(value, PRIMARY_KEY)?;
    let primary_key = columns
        .iter()
        .position(|column| column.name == key)
        .ok_or_else(|| RowError::Corrupt(format!("{name} names the missing primary key {key}")))?;
    Ok(TableDesc { name, columns, primary_key })
}

const NAME: &str = "name";
const TYPE: &str = "type";
const NOT_NULL: &str = "not_null";
const PRIMARY_KEY: &str = "primary_key";
const COLUMNS: &str = "columns";

/// Every column type, so a stored type name maps back to exactly one.
const TYPES: [LType; 8] = [
    LType::Json,
    LType::Text,
    LType::Int,
    LType::Numeric,
    LType::Bool,
    LType::Timestamptz,
    LType::Interval,
    LType::Unknown,
];

fn field<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    match value {
        Value::Map(fields) => fields.get(name),
        _ => None,
    }
}

fn text(value: &Value, name: &str) -> Result<String, RowError> {
    match field(value, name) {
        Some(Value::Str(s)) => Ok(s.clone()),
        _ => Err(RowError::Corrupt(format!("a table description has no text field {name}"))),
    }
}

fn ltype(name: &str) -> Result<LType, RowError> {
    TYPES
        .into_iter()
        .find(|ty| ty.to_string() == name)
        .ok_or_else(|| RowError::Corrupt(format!("a column has the unknown type {name}")))
}
