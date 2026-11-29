//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Group keys and aggregate state.
//!
//! Within a segment, string keys borrow from the segment's arrays and
//! dictionary columns key by dictionary key, so building a key allocates
//! nothing. Keys become owned strings when a segment's groups merge with the
//! others.

use std::ops::Range;

use ahash::RandomState;
use arrow_array::cast::AsArray;
use arrow_array::types::Int32Type;
use arrow_array::{
    Array, ArrayRef, BooleanArray, DictionaryArray, Float64Array, Int64Array, StringArray,
};
use arrow_schema::ArrowError;
use hashbrown::HashSet;

use crate::exec::bind::{Bound, boolean, int};
use crate::plan::Scalar;
use crate::segment::ScalarType;

/// Fixed seeds, so every morsel hashes a value the same way: distinct sets
/// from different morsels can be unioned, and a group key lands in the same
/// merge partition from every morsel.
const DISTINCT_SEEDS: [u64; 4] =
    [0x243f_6a88_85a3_08d3, 0x1319_8a2e_0370_7344, 0xa409_3822_299f_31d0, 0x082e_fa98_ec4e_6c89];

/// One component of a group key within a segment.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum KeyPart<'a> {
    Null,
    Bool(bool),
    Int(i64),
    /// The bits of an `f64`, so keys hash; grouping follows `total_cmp`.
    Float(u64),
    Str(&'a str),
    /// A key into the dictionary of this group expression's string column.
    Dict(i32),
}

/// One component of a group key after merging segments.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum OwnedPart {
    Null,
    Bool(bool),
    Int(i64),
    Float(u64),
    Str(String),
}

impl OwnedPart {
    pub(crate) fn into_scalar(self) -> Scalar {
        match self {
            Self::Null => Scalar::Null,
            Self::Bool(value) => Scalar::Bool(value),
            Self::Int(value) => Scalar::Int(value),
            Self::Float(bits) => Scalar::Float(f64::from_bits(bits)),
            Self::Str(value) => Scalar::Str(value),
        }
    }
}

/// A value with dictionary keys resolved, for hashing into distinct sets.
#[derive(Hash)]
enum Distinct<'a> {
    Bool(bool),
    Int(i64),
    Float(u64),
    Str(&'a str),
}

/// Reads one expression's value at each row of a morsel.
pub(crate) enum Reader<'a> {
    Null,
    Const(KeyPart<'a>),
    Bool(BooleanArray),
    Int(Int64Array),
    Float(Float64Array),
    /// A segment column, read at `offset + row` so keys borrow from it.
    Str(&'a StringArray, usize),
    Dict(&'a DictionaryArray<Int32Type>, usize),
    /// A path with several types; at most one is valid in a row.
    Mixed(Vec<Reader<'a>>),
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bound: &Bound<'a>, rows: &Range<usize>) -> Result<Self, ArrowError> {
        Ok(match bound {
            Bound::Null => Self::Null,
            Bound::Const(value) => Self::Const(match value {
                Scalar::Null => KeyPart::Null,
                Scalar::Bool(value) => KeyPart::Bool(*value),
                Scalar::Int(value) => KeyPart::Int(*value),
                Scalar::Float(value) => KeyPart::Float(value.to_bits()),
                Scalar::Str(value) => KeyPart::Str(value),
            }),
            Bound::Columns(columns) => {
                let mut readers: Vec<Self> =
                    columns.iter().map(|(array, ty)| Self::column(array, *ty, rows)).collect();
                if readers.len() == 1 { readers.swap_remove(0) } else { Self::Mixed(readers) }
            }
            Bound::DictIn(..) | Bound::Eq(..) | Bound::And(_) | Bound::Or(_) => {
                Self::Bool(boolean(bound, rows)?)
            }
            Bound::CastInt(_) | Bound::HourOfMicros(_) => Self::Int(int(bound, rows)?),
        })
    }

    fn column(array: &'a ArrayRef, ty: ScalarType, rows: &Range<usize>) -> Self {
        let slice = || array.slice(rows.start, rows.len());
        match ty {
            ScalarType::Bool => Self::Bool(slice().as_boolean().clone()),
            ScalarType::Int => Self::Int(slice().as_primitive().clone()),
            ScalarType::Float => Self::Float(slice().as_primitive().clone()),
            ScalarType::Str | ScalarType::Json => match array.as_dictionary_opt::<Int32Type>() {
                Some(dictionary) => Self::Dict(dictionary, rows.start),
                None => Self::Str(array.as_string::<i32>(), rows.start),
            },
        }
    }

    pub(crate) fn part(&self, row: usize) -> KeyPart<'a> {
        match self {
            Self::Null => KeyPart::Null,
            Self::Const(part) => *part,
            Self::Bool(array) => {
                valid(array, row).map_or(KeyPart::Null, |()| KeyPart::Bool(array.value(row)))
            }
            Self::Int(array) => {
                valid(array, row).map_or(KeyPart::Null, |()| KeyPart::Int(array.value(row)))
            }
            Self::Float(array) => valid(array, row)
                .map_or(KeyPart::Null, |()| KeyPart::Float(array.value(row).to_bits())),
            Self::Str(array, offset) => valid(*array, offset + row)
                .map_or(KeyPart::Null, |()| KeyPart::Str(array.value(offset + row))),
            Self::Dict(dictionary, offset) => {
                let keys = dictionary.keys();
                valid(keys, offset + row)
                    .map_or(KeyPart::Null, |()| KeyPart::Dict(keys.value(offset + row)))
            }
            Self::Mixed(readers) => readers
                .iter()
                .map(|reader| reader.part(row))
                .find(|part| *part != KeyPart::Null)
                .unwrap_or(KeyPart::Null),
        }
    }

    /// The dictionary that `KeyPart::Dict` parts from this reader index.
    pub(crate) fn dictionary(&self) -> Option<&'a StringArray> {
        match self {
            Self::Dict(dictionary, _) => Some(dictionary.values().as_string::<i32>()),
            Self::Mixed(readers) => readers.iter().find_map(Reader::dictionary),
            _ => None,
        }
    }

    /// The value's hash for a distinct count, or `None` for `Null`.
    fn distinct(&self, row: usize, hasher: &RandomState) -> Option<u64> {
        let value = match self.part(row) {
            KeyPart::Null => return None,
            KeyPart::Bool(value) => Distinct::Bool(value),
            KeyPart::Int(value) => Distinct::Int(value),
            KeyPart::Float(bits) => Distinct::Float(bits),
            KeyPart::Str(value) => Distinct::Str(value),
            KeyPart::Dict(key) => Distinct::Str(resolve(self.dictionary()?, key)),
        };
        Some(hasher.hash_one(value))
    }
}

fn valid(array: &dyn Array, row: usize) -> Option<()> {
    array.is_valid(row).then_some(())
}

pub(crate) fn resolve(dictionary: &StringArray, key: i32) -> &str {
    dictionary.value(usize::try_from(key).unwrap_or(usize::MAX))
}

pub(crate) fn own(part: KeyPart<'_>, dictionary: Option<&StringArray>) -> OwnedPart {
    match (part, dictionary) {
        (KeyPart::Null, _) | (KeyPart::Dict(_), None) => OwnedPart::Null,
        (KeyPart::Bool(value), _) => OwnedPart::Bool(value),
        (KeyPart::Int(value), _) => OwnedPart::Int(value),
        (KeyPart::Float(bits), _) => OwnedPart::Float(bits),
        (KeyPart::Str(value), _) => OwnedPart::Str(value.to_owned()),
        (KeyPart::Dict(key), Some(dictionary)) => {
            OwnedPart::Str(resolve(dictionary, key).to_owned())
        }
    }
}

/// An aggregate's input over one morsel.
pub(crate) enum Input<'a> {
    CountStar,
    Distinct(Reader<'a>),
    Min(Int64Array),
    Max(Int64Array),
}

/// An aggregate's state for one group.
#[derive(Clone)]
pub(crate) enum Acc {
    Count(i64),
    /// Hashes of the distinct values, so the count is exact up to 64-bit
    /// hash collisions.
    Distinct(HashSet<u64>),
    Min(Option<i64>),
    Max(Option<i64>),
}

impl Acc {
    pub(crate) fn add(&mut self, input: &Input<'_>, row: usize, hasher: &RandomState) {
        match (self, input) {
            (Self::Count(count), Input::CountStar) => *count += 1,
            (Self::Distinct(set), Input::Distinct(reader)) => {
                if let Some(hash) = reader.distinct(row, hasher) {
                    set.insert(hash);
                }
            }
            (Self::Min(least), Input::Min(values)) => {
                if values.is_valid(row) {
                    let value = values.value(row);
                    *least = Some(least.map_or(value, |least| least.min(value)));
                }
            }
            (Self::Max(greatest), Input::Max(values)) => {
                if values.is_valid(row) {
                    let value = values.value(row);
                    *greatest = Some(greatest.map_or(value, |greatest| greatest.max(value)));
                }
            }
            _ => unreachable!("states and inputs are built from the same aggregates"),
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        match (self, other) {
            (Self::Count(count), Self::Count(other)) => *count += other,
            (Self::Distinct(set), Self::Distinct(other)) => {
                if set.len() < other.len() {
                    let smaller = std::mem::replace(set, other);
                    set.extend(smaller);
                } else {
                    set.extend(other);
                }
            }
            (Self::Min(least), Self::Min(other)) => {
                *least = (*least).into_iter().chain(other).min();
            }
            (Self::Max(greatest), Self::Max(other)) => {
                *greatest = (*greatest).into_iter().chain(other).max();
            }
            _ => unreachable!("states are built from the same aggregates"),
        }
    }

    pub(crate) fn finish(self) -> Scalar {
        match self {
            Self::Count(count) => Scalar::Int(count),
            Self::Distinct(set) => Scalar::Int(i64::try_from(set.len()).unwrap_or(i64::MAX)),
            Self::Min(value) | Self::Max(value) => value.map_or(Scalar::Null, Scalar::Int),
        }
    }
}

pub(crate) fn fixed_hasher() -> RandomState {
    let [a, b, c, d] = DISTINCT_SEEDS;
    RandomState::with_seeds(a, b, c, d)
}
