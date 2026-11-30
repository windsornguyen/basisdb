//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The binary form of a document value: a tag byte, then its contents.

use std::collections::BTreeMap;

use basisdb_mvcc::{OrderedF64, Value};

use crate::codec::{Reader, put_bytes, put_varint};
use crate::error::Corruption;

/// Documents arrive as JSON, which the API parses at most 128 levels deep.
const MAX_DEPTH: usize = 256;

pub(crate) fn encode(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(0),
        Value::Bool(flag) => out.extend_from_slice(&[1, u8::from(*flag)]),
        Value::Int(number) => {
            out.push(2);
            out.extend_from_slice(&number.to_be_bytes());
        }
        Value::Float(number) => {
            out.push(3);
            out.extend_from_slice(&number.get().to_bits().to_be_bytes());
        }
        Value::Str(text) => {
            out.push(4);
            put_bytes(out, text.as_bytes());
        }
        Value::Bytes(bytes) => {
            out.push(5);
            put_bytes(out, bytes);
        }
        Value::List(items) => {
            out.push(6);
            put_varint(out, items.len() as u64);
            for item in items {
                encode(out, item);
            }
        }
        Value::Map(fields) => {
            out.push(7);
            put_varint(out, fields.len() as u64);
            for (name, field) in fields {
                put_bytes(out, name.as_bytes());
                encode(out, field);
            }
        }
    }
}

pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Value, Corruption> {
    decode_at(reader, 0)
}

fn decode_at(reader: &mut Reader<'_>, depth: usize) -> Result<Value, Corruption> {
    if depth > MAX_DEPTH {
        return Err(Corruption::Depth(MAX_DEPTH));
    }
    Ok(match reader.byte("document tag")? {
        0 => Value::Null,
        1 => Value::Bool(reader.byte("bool")? != 0),
        2 => Value::Int(i64::from_be_bytes(reader.u64("int")?.to_be_bytes())),
        3 => Value::Float(OrderedF64::new(f64::from_bits(reader.u64("float")?))),
        4 => Value::Str(text(reader)?),
        5 => Value::Bytes(reader.bytes("bytes")?.to_vec()),
        6 => {
            let len = reader.length()?;
            let items = (0..len).map(|_| decode_at(reader, depth + 1));
            Value::List(items.collect::<Result<_, _>>()?)
        }
        7 => {
            let len = reader.length()?;
            let mut fields = BTreeMap::new();
            for _ in 0..len {
                let name = text(reader)?;
                fields.insert(name, decode_at(reader, depth + 1)?);
            }
            Value::Map(fields)
        }
        other => return Err(Corruption::Tag { what: "document", found: other }),
    })
}

fn text(reader: &mut Reader<'_>) -> Result<String, Corruption> {
    let bytes = reader.bytes("string")?;
    String::from_utf8(bytes.to_vec()).map_err(|_| Corruption::Utf8)
}
