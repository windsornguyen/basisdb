//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Bounded conversions between document values and the public transaction API.

use basisdb_mvcc::{MAX_VALUE_BYTES, OrderedF64, PathSeg, Value};
use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::{
    path_segment::Step, typed_value::Kind,
};
use basisdb_proto::generated::basisdb::kv::v1::{PathSegment, TypedValue, ValueList, ValueMap};
use connectrpc::ConnectError;

/// Bound recursive values and field lookups independently of request byte limits.
const MAX_DEPTH: usize = 64;

pub(crate) fn path_of(
    path: &[PathSegment],
    bytes: &mut usize,
) -> Result<Vec<PathSeg>, ConnectError> {
    if path.len() > MAX_DEPTH {
        return Err(ConnectError::invalid_argument("field path exceeds 64 segments"));
    }
    path.iter()
        .map(|segment| {
            *bytes += 8;
            match &segment.step {
                Some(Step::Key(key)) => {
                    *bytes += key.len();
                    Ok(PathSeg::Key(key.clone()))
                }
                Some(Step::Index(index)) => {
                    usize::try_from(*index).map(PathSeg::Index).map_err(|_| {
                        ConnectError::invalid_argument("field index exceeds platform limit")
                    })
                }
                None => Err(ConnectError::invalid_argument("field path segment has no step")),
            }
        })
        .collect()
}

pub(crate) fn value_of(wire: &TypedValue, bytes: &mut usize) -> Result<Value, ConnectError> {
    let mut size = 0;
    let value = decode(wire, 0, &mut size)?;
    *bytes += size;
    Ok(value)
}

fn decode(wire: &TypedValue, depth: usize, size: &mut usize) -> Result<Value, ConnectError> {
    *size += 8;
    if depth > MAX_DEPTH || *size > MAX_VALUE_BYTES {
        return Err(ConnectError::invalid_argument("typed value exceeds depth or size limit"));
    }
    let value = match &wire.kind {
        Some(Kind::NullValue(_)) => Value::Null,
        Some(Kind::BoolValue(value)) => Value::Bool(*value),
        Some(Kind::IntValue(value)) => Value::Int(*value),
        Some(Kind::FloatValue(value)) => Value::Float(OrderedF64::new(*value)),
        Some(Kind::StringValue(value)) => {
            *size += value.len();
            Value::Str(value.clone())
        }
        Some(Kind::BytesValue(value)) => {
            *size += value.len();
            Value::Bytes(value.clone())
        }
        Some(Kind::ListValue(list)) => Value::List(
            list.values
                .iter()
                .map(|value| decode(value, depth + 1, size))
                .collect::<Result<_, _>>()?,
        ),
        Some(Kind::MapValue(map)) => {
            let mut fields = std::collections::BTreeMap::new();
            // Sorting makes validation and the replicated representation deterministic.
            let mut entries: Vec<_> = map.fields.iter().collect();
            entries.sort_by_key(|(key, _)| *key);
            for (key, value) in entries {
                *size += key.len();
                fields.insert(key.clone(), decode(value, depth + 1, size)?);
            }
            Value::Map(fields)
        }
        None => return Err(ConnectError::invalid_argument("typed value has no kind")),
    };
    if *size > MAX_VALUE_BYTES {
        return Err(ConnectError::invalid_argument("typed value exceeds size limit"));
    }
    Ok(value)
}

pub(crate) fn wire_value(value: Value) -> TypedValue {
    let kind = match value {
        Value::Null => Kind::NullValue(true),
        Value::Bool(value) => Kind::BoolValue(value),
        Value::Int(value) => Kind::IntValue(value),
        Value::Float(value) => Kind::FloatValue(value.get()),
        Value::Str(value) => Kind::StringValue(value),
        Value::Bytes(value) => Kind::BytesValue(value),
        Value::List(values) => Kind::ListValue(Box::new(ValueList {
            values: values.into_iter().map(wire_value).collect(),
            ..Default::default()
        })),
        Value::Map(fields) => Kind::MapValue(Box::new(ValueMap {
            fields: fields.into_iter().map(|(key, value)| (key, wire_value(value))).collect(),
            ..Default::default()
        })),
    };
    TypedValue { kind: Some(kind), ..Default::default() }
}
