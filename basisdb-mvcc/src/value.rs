//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The value tree: one schemaless document, ordered so it can be a sort key.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A document value. Its order is the variant order, then the contents.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(OrderedF64),
    Str(String),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Map(BTreeMap<String, Value>),
}

/// An `f64` with a total order: negative NaN, negative numbers, -0, +0,
/// positive numbers, positive NaN. Equality agrees with the order, so -0 and
/// +0 differ and a NaN equals only a NaN with the same bits.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OrderedF64(f64);

impl OrderedF64 {
    pub fn new(value: f64) -> Self {
        OrderedF64(value)
    }

    pub fn get(self) -> f64 {
        self.0
    }

    // Flipping every bit of a negative number and only the sign bit of a
    // positive one makes the unsigned bit patterns sort as the floats do.
    fn key(self) -> u64 {
        let bits = self.0.to_bits();
        if bits >> 63 == 1 { !bits } else { bits | 1 << 63 }
    }
}

impl PartialEq for OrderedF64 {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for OrderedF64 {}

impl PartialOrd for OrderedF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(&other.key())
    }
}

impl std::hash::Hash for OrderedF64 {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

/// One step of a path into a value: a map key or a list index.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PathSeg {
    Key(String),
    Index(usize),
}

/// Why a path does not lead where an edit needs it to. `at` is the position
/// of the failing segment in the path.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PathError {
    #[error("Path segment {at} is a {expected} step, but the value there is {found}.")]
    TypeMismatch { at: usize, expected: &'static str, found: &'static str },
    #[error("Path segment {at} indexes {index} into a list of length {len}.")]
    IndexOutOfRange { at: usize, index: usize, len: usize },
    #[error("An unset path must name at least one segment.")]
    EmptyPath,
}

/// Why a value and a JSON document cannot convert.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum JsonError {
    #[error("The JSON number {0} does not fit an f64.")]
    OutOfRange(String),
    #[error("The float {0} has no JSON form.")]
    NonFinite(f64),
    #[error("Bytes have no JSON form.")]
    Bytes,
}

/// What one value costs a result besides its data, near its width in memory.
/// A constant and not `size_of`, so replicas of different builds cut a result
/// at the same key.
const NODE_BYTES: usize = 32;

impl Value {
    /// The bytes of data the value carries, which a store counts against
    /// its size limit. Scalars count their in-memory width.
    pub fn payload_bytes(&self) -> usize {
        match self {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Int(_) | Value::Float(_) => 8,
            Value::Str(text) => text.len(),
            Value::Bytes(bytes) => bytes.len(),
            Value::List(items) => items.iter().map(Value::payload_bytes).sum(),
            Value::Map(fields) => {
                fields.iter().map(|(key, value)| key.len() + value.payload_bytes()).sum()
            }
        }
    }

    /// The bytes the value takes in a result. Every nested value pays
    /// `NODE_BYTES`, so a document of many empty fields is not free.
    pub fn result_bytes(&self) -> usize {
        let held = match self {
            Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) => 0,
            Value::Str(text) => text.len(),
            Value::Bytes(bytes) => bytes.len(),
            Value::List(items) => items.iter().map(Value::result_bytes).sum(),
            Value::Map(fields) => {
                fields.iter().map(|(key, value)| key.len() + value.result_bytes()).sum()
            }
        };
        NODE_BYTES + held
    }

    pub fn get(&self, path: &[PathSeg]) -> Option<&Value> {
        let mut value = self;
        for seg in path {
            value = match (value, seg) {
                (Value::Map(map), PathSeg::Key(key)) => map.get(key)?,
                (Value::List(list), PathSeg::Index(index)) => list.get(*index)?,
                _ => return None,
            };
        }
        Some(value)
    }

    /// Set the value at `path`, creating missing map keys along the way. A
    /// failed set leaves `self` unchanged.
    pub fn set(&mut self, path: &[PathSeg], value: Value) -> Result<(), PathError> {
        self.set_at(path, value, 0)
    }

    // A missing key's subtree is built aside and inserted only once it is
    // complete, so an error deeper down leaves no half-made maps behind.
    fn set_at(&mut self, path: &[PathSeg], value: Value, at: usize) -> Result<(), PathError> {
        let Some((seg, rest)) = path.split_first() else {
            *self = value;
            return Ok(());
        };
        match (self, seg) {
            (Value::Map(map), PathSeg::Key(key)) => {
                if let Some(child) = map.get_mut(key) {
                    return child.set_at(rest, value, at + 1);
                }
                let mut child = Value::Map(BTreeMap::new());
                child.set_at(rest, value, at + 1)?;
                map.insert(key.clone(), child);
                Ok(())
            }
            (Value::List(list), PathSeg::Index(index)) => {
                let len = list.len();
                match list.get_mut(*index) {
                    Some(child) => child.set_at(rest, value, at + 1),
                    None => Err(PathError::IndexOutOfRange { at, index: *index, len }),
                }
            }
            (value, seg) => Err(value.mismatch(seg, at)),
        }
    }

    /// Remove the value at `path` and return it, or `None` when a map key on
    /// the path is missing.
    pub fn unset(&mut self, path: &[PathSeg]) -> Result<Option<Value>, PathError> {
        let Some((last, parents)) = path.split_last() else {
            return Err(PathError::EmptyPath);
        };
        let mut parent = self;
        for (at, seg) in parents.iter().enumerate() {
            match parent.child_mut(seg, at)? {
                Some(child) => parent = child,
                None => return Ok(None),
            }
        }
        let at = parents.len();
        match (parent, last) {
            (Value::Map(map), PathSeg::Key(key)) => Ok(map.remove(key)),
            (Value::List(list), PathSeg::Index(index)) if *index < list.len() => {
                Ok(Some(list.remove(*index)))
            }
            (Value::List(list), PathSeg::Index(index)) => {
                Err(PathError::IndexOutOfRange { at, index: *index, len: list.len() })
            }
            (value, seg) => Err(value.mismatch(seg, at)),
        }
    }

    /// The child `seg` names, or `None` for a missing map key.
    fn child_mut(&mut self, seg: &PathSeg, at: usize) -> Result<Option<&mut Value>, PathError> {
        match (self, seg) {
            (Value::Map(map), PathSeg::Key(key)) => Ok(map.get_mut(key)),
            (Value::List(list), PathSeg::Index(index)) => {
                let len = list.len();
                let error = PathError::IndexOutOfRange { at, index: *index, len };
                list.get_mut(*index).map(Some).ok_or(error)
            }
            (value, seg) => Err(value.mismatch(seg, at)),
        }
    }

    fn mismatch(&self, seg: &PathSeg, at: usize) -> PathError {
        let expected = match seg {
            PathSeg::Key(_) => "map key",
            PathSeg::Index(_) => "list index",
        };
        PathError::TypeMismatch { at, expected, found: self.kind() }
    }

    /// The variant's name, with its article, for error messages.
    pub fn kind(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "a bool",
            Value::Int(_) => "an int",
            Value::Float(_) => "a float",
            Value::Str(_) => "a string",
            Value::Bytes(_) => "bytes",
            Value::List(_) => "a list",
            Value::Map(_) => "a map",
        }
    }

    /// Integers that fit an `i64` become `Int`; every other number becomes
    /// `Float`.
    pub fn from_json(json: serde_json::Value) -> Result<Value, JsonError> {
        Ok(match json {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Bool(b),
            serde_json::Value::Number(n) => match (n.as_i64(), n.as_f64()) {
                (Some(i), _) => Value::Int(i),
                (None, Some(f)) => Value::Float(OrderedF64(f)),
                // Only serde_json's arbitrary_precision admits a number past f64.
                (None, None) => return Err(JsonError::OutOfRange(n.to_string())),
            },
            serde_json::Value::String(s) => Value::Str(s),
            serde_json::Value::Array(items) => {
                Value::List(items.into_iter().map(Value::from_json).collect::<Result<_, _>>()?)
            }
            serde_json::Value::Object(fields) => Value::Map(
                fields
                    .into_iter()
                    .map(|(key, value)| Ok((key, Value::from_json(value)?)))
                    .collect::<Result<_, JsonError>>()?,
            ),
        })
    }

    pub fn to_json(&self) -> Result<serde_json::Value, JsonError> {
        Ok(match self {
            Value::Null => serde_json::Value::Null,
            Value::Bool(b) => serde_json::Value::Bool(*b),
            Value::Int(i) => serde_json::Value::from(*i),
            Value::Float(f) => serde_json::Number::from_f64(f.0)
                .map(serde_json::Value::Number)
                .ok_or(JsonError::NonFinite(f.0))?,
            Value::Str(s) => serde_json::Value::String(s.clone()),
            Value::Bytes(_) => return Err(JsonError::Bytes),
            Value::List(items) => serde_json::Value::Array(
                items.iter().map(Value::to_json).collect::<Result<_, _>>()?,
            ),
            Value::Map(fields) => serde_json::Value::Object(
                fields
                    .iter()
                    .map(|(key, value)| Ok((key.clone(), value.to_json()?)))
                    .collect::<Result<_, JsonError>>()?,
            ),
        })
    }
}
