//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Binding a plan's expressions to one segment's columns, and evaluating the
//! bound expressions over a morsel of rows.
//!
//! Binding is where type checking picks columns. A path compared with a
//! string reads only the path's `Str` column, a path under `HourOfMicros`,
//! `Min` or `Max` reads only its `Int` column, and a path with no expected
//! type reads every column of the path, which hold disjoint rows.

use std::ops::Range;
use std::sync::Arc;

use arrow_arith::boolean::{and_kleene, or_kleene};
use arrow_array::cast::AsArray;
use arrow_array::types::{Int32Type, Int64Type};
use arrow_array::{
    Array, ArrayRef, BooleanArray, Datum, DictionaryArray, Float64Array, Int64Array, StringArray,
};
use arrow_buffer::{BooleanBuffer, NullBuffer};
use arrow_schema::{ArrowError, DataType};
use arrow_select::take::take;

use crate::plan::{Expr, Scalar};
use crate::scalar::{self, equal, float_to_int, hour, parse_int};
use crate::segment::{ScalarType, Segment};

/// The column type an expression's context expects, if any.
#[derive(Clone, Copy)]
pub(crate) enum Want {
    Any,
    Type(ScalarType),
}

/// An expression bound to one segment.
pub(crate) enum Bound<'a> {
    Null,
    Const(&'a Scalar),
    /// A path's columns that match the context, each of a distinct type.
    Columns(Vec<(&'a ArrayRef, ScalarType)>),
    /// A dictionary column equal to one of these keys: a string comparison
    /// answered by looking each literal up once per segment.
    DictIn(&'a DictionaryArray<Int32Type>, Vec<i32>),
    Eq(Box<Bound<'a>>, Box<Bound<'a>>),
    And(Vec<Bound<'a>>),
    Or(Vec<Bound<'a>>),
    CastInt(Box<Bound<'a>>),
    HourOfMicros(Box<Bound<'a>>),
}

fn static_type(expr: &Expr) -> Option<ScalarType> {
    match expr {
        Expr::Path(_) | Expr::Lit(Scalar::Null) => None,
        Expr::Lit(Scalar::Bool(_)) | Expr::Eq(..) | Expr::And(_) | Expr::In(..) => {
            Some(ScalarType::Bool)
        }
        Expr::Lit(Scalar::Int(_)) | Expr::CastInt(_) | Expr::HourOfMicros(_) => {
            Some(ScalarType::Int)
        }
        Expr::Lit(Scalar::Float(_)) => Some(ScalarType::Float),
        Expr::Lit(Scalar::Str(_)) => Some(ScalarType::Str),
    }
}

fn want_of(expr: &Expr) -> Want {
    static_type(expr).map_or(Want::Any, Want::Type)
}

pub(crate) fn bind<'a>(expr: &'a Expr, segment: &'a Segment, want: Want) -> Bound<'a> {
    match expr {
        Expr::Path(path) => columns(segment, path, want),
        Expr::Lit(Scalar::Null) => Bound::Null,
        Expr::Lit(value) => Bound::Const(value),
        Expr::Eq(a, b) => {
            let a_bound = bind(a, segment, want_of(b));
            let b_bound = bind(b, segment, want_of(a));
            bind_eq(a_bound, b_bound)
        }
        Expr::And(terms) => Bound::And(
            terms.iter().map(|term| bind(term, segment, Want::Type(ScalarType::Bool))).collect(),
        ),
        Expr::In(value, items) => bind_in(value, items, segment),
        Expr::CastInt(value) => Bound::CastInt(Box::new(bind(value, segment, Want::Any))),
        Expr::HourOfMicros(value) => {
            Bound::HourOfMicros(Box::new(bind(value, segment, Want::Type(ScalarType::Int))))
        }
    }
}

fn columns<'a>(segment: &'a Segment, path: &[String], want: Want) -> Bound<'a> {
    let found: Vec<_> = match want {
        Want::Type(ty) => segment.column(path, ty).map(|array| (array, ty)).into_iter().collect(),
        Want::Any => segment
            .columns()
            .iter()
            .filter(|column| column.path == path && column.ty != ScalarType::Json)
            .map(|column| (&column.array, column.ty))
            .collect(),
    };
    if found.is_empty() { Bound::Null } else { Bound::Columns(found) }
}

fn dictionary<'a>(bound: &Bound<'a>) -> Option<&'a DictionaryArray<Int32Type>> {
    match bound {
        Bound::Columns(columns) => match columns.as_slice() {
            [(array, ScalarType::Str)] => array.as_dictionary_opt::<Int32Type>(),
            _ => None,
        },
        _ => None,
    }
}

/// The dictionary of a bound path's string column, for turning dictionary
/// keys in group keys back into strings.
pub(crate) fn string_dictionary<'a>(bound: &Bound<'a>) -> Option<&'a StringArray> {
    let Bound::Columns(columns) = bound else { return None };
    columns
        .iter()
        .find(|(_, ty)| *ty == ScalarType::Str)
        .and_then(|(array, _)| array.as_dictionary_opt::<Int32Type>())
        .map(|dictionary| dictionary.values().as_string::<i32>())
}

/// The dictionary keys holding these strings; a string not in the
/// dictionary matches no row.
fn dictionary_keys(dictionary: &DictionaryArray<Int32Type>, wanted: &[&str]) -> Vec<i32> {
    let values = dictionary.values().as_string::<i32>();
    (0..values.len())
        .filter(|&index| values.is_valid(index) && wanted.contains(&values.value(index)))
        .filter_map(|index| i32::try_from(index).ok())
        .collect()
}

fn bind_eq<'a>(a: Bound<'a>, b: Bound<'a>) -> Bound<'a> {
    match (a, b) {
        (Bound::Null, _) | (_, Bound::Null) => Bound::Null,
        (Bound::Const(a), Bound::Const(b)) => match equal(a, b) {
            Scalar::Bool(true) => Bound::Const(&Scalar::Bool(true)),
            Scalar::Bool(false) => Bound::Const(&Scalar::Bool(false)),
            _ => Bound::Null,
        },
        (a, b) => match (dictionary(&a), &a, dictionary(&b), &b) {
            (Some(dictionary), _, _, Bound::Const(Scalar::Str(text)))
            | (_, Bound::Const(Scalar::Str(text)), Some(dictionary), _) => {
                Bound::DictIn(dictionary, dictionary_keys(dictionary, &[text]))
            }
            _ => Bound::Eq(Box::new(a), Box::new(b)),
        },
    }
}

/// `In` is the OR of `Eq` against each item; the string items share one
/// dictionary lookup when the value is a dictionary column.
fn bind_in<'a>(value: &'a Expr, items: &'a [Scalar], segment: &'a Segment) -> Bound<'a> {
    let strings = bind(value, segment, Want::Type(ScalarType::Str));
    let mut terms = Vec::new();
    let mut rest: Vec<&Scalar> = items.iter().collect();
    if let Some(dictionary) = dictionary(&strings) {
        let wanted: Vec<&str> = items
            .iter()
            .filter_map(|item| match item {
                Scalar::Str(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        terms.push(Bound::DictIn(dictionary, dictionary_keys(dictionary, &wanted)));
        rest.retain(|item| !matches!(item, Scalar::Str(_)));
    }
    for item in rest {
        let ty = static_type(&Expr::Lit(item.clone()));
        let column = bind(value, segment, ty.map_or(Want::Any, Want::Type));
        let item = match item {
            Scalar::Null => Bound::Null,
            item => Bound::Const(item),
        };
        terms.push(bind_eq(column, item));
    }
    Bound::Or(terms)
}

/// One typed operand of a comparison: a morsel-length array, or a constant.
enum Side {
    Array(ArrayRef),
    Constant(arrow_array::Scalar<ArrayRef>),
}

impl Side {
    fn datum(&self) -> &dyn Datum {
        match self {
            Self::Array(array) => array,
            Self::Constant(constant) => constant,
        }
    }
}

fn constant_array(value: &Scalar) -> Option<(ArrayRef, ScalarType)> {
    let array: ArrayRef = match value {
        Scalar::Null => return None,
        Scalar::Bool(value) => Arc::new(BooleanArray::from(vec![*value])),
        Scalar::Int(value) => Arc::new(Int64Array::from(vec![*value])),
        Scalar::Float(value) => Arc::new(Float64Array::from(vec![*value])),
        Scalar::Str(value) => Arc::new(StringArray::from(vec![value.as_str()])),
    };
    let ty = static_type(&Expr::Lit(value.clone()))?;
    Some((array, ty))
}

/// The operand's values over `rows`, one entry per type it can hold.
fn sides(bound: &Bound<'_>, rows: &Range<usize>) -> Result<Vec<(Side, ScalarType)>, ArrowError> {
    let len = rows.len();
    Ok(match bound {
        Bound::Null => Vec::new(),
        Bound::Const(value) => constant_array(value)
            .map(|(array, ty)| (Side::Constant(arrow_array::Scalar::new(array)), ty))
            .into_iter()
            .collect(),
        Bound::Columns(columns) => columns
            .iter()
            .map(|(array, ty)| (Side::Array(array.slice(rows.start, len)), *ty))
            .collect(),
        Bound::DictIn(..) | Bound::Eq(..) | Bound::And(_) | Bound::Or(_) => {
            vec![(Side::Array(Arc::new(boolean(bound, rows)?)), ScalarType::Bool)]
        }
        Bound::CastInt(_) | Bound::HourOfMicros(_) => {
            vec![(Side::Array(Arc::new(int(bound, rows)?)), ScalarType::Int)]
        }
    })
}

/// Evaluates a boolean expression over `rows`; any other type is `Null`.
pub(crate) fn boolean(bound: &Bound<'_>, rows: &Range<usize>) -> Result<BooleanArray, ArrowError> {
    let len = rows.len();
    match bound {
        Bound::Const(Scalar::Bool(value)) => Ok(constant(*value, len)),
        Bound::Columns(columns) => {
            Ok(columns.iter().find(|(_, ty)| *ty == ScalarType::Bool).map_or_else(
                || BooleanArray::new_null(len),
                |(array, _)| array.slice(rows.start, len).as_boolean().clone(),
            ))
        }
        Bound::DictIn(dictionary, keys) => {
            let slice = dictionary.keys().slice(rows.start, len);
            let values = slice.values();
            // One key compares without a loop per row, so the comparison vectorizes.
            let matches = match keys.as_slice() {
                [key] => BooleanBuffer::collect_bool(len, |row| values[row] == *key),
                _ => BooleanBuffer::collect_bool(len, |row| keys.contains(&values[row])),
            };
            Ok(BooleanArray::new(matches, slice.nulls().cloned()))
        }
        Bound::Eq(a, b) => compare(a, b, rows),
        Bound::And(terms) => fold(terms, rows, true, and_kleene),
        Bound::Or(terms) => fold(terms, rows, false, or_kleene),
        Bound::Null | Bound::Const(_) | Bound::CastInt(_) | Bound::HourOfMicros(_) => {
            Ok(BooleanArray::new_null(len))
        }
    }
}

fn constant(value: bool, len: usize) -> BooleanArray {
    let values = if value { BooleanBuffer::new_set(len) } else { BooleanBuffer::new_unset(len) };
    BooleanArray::new(values, None)
}

fn fold(
    terms: &[Bound<'_>],
    rows: &Range<usize>,
    identity: bool,
    combine: fn(&BooleanArray, &BooleanArray) -> Result<BooleanArray, ArrowError>,
) -> Result<BooleanArray, ArrowError> {
    let mut result = constant(identity, rows.len());
    for term in terms {
        result = combine(&result, &boolean(term, rows)?)?;
    }
    Ok(result)
}

/// SQL equality over operands that may each hold several types. A row has at
/// most one value on each side, so at most one same-typed pair is valid.
fn compare(a: &Bound<'_>, b: &Bound<'_>, rows: &Range<usize>) -> Result<BooleanArray, ArrowError> {
    let len = rows.len();
    let mut values = BooleanBuffer::new_unset(len);
    let mut valid = BooleanBuffer::new_unset(len);
    let right = sides(b, rows)?;
    for (left, left_ty) in sides(a, rows)? {
        for (right, _) in right.iter().filter(|(_, ty)| *ty == left_ty) {
            let result = arrow_ord::cmp::eq(left.datum(), right.datum())?;
            let result_valid = result
                .nulls()
                .map_or_else(|| BooleanBuffer::new_set(len), |nulls| nulls.inner().clone());
            values = &values | &(result.values() & &result_valid);
            valid = &valid | &result_valid;
        }
    }
    Ok(BooleanArray::new(values, Some(NullBuffer::new(valid))))
}

/// Evaluates an integer expression over `rows`; any other type is `Null`.
pub(crate) fn int(bound: &Bound<'_>, rows: &Range<usize>) -> Result<Int64Array, ArrowError> {
    let len = rows.len();
    match bound {
        Bound::Const(Scalar::Int(value)) => Ok(Int64Array::from_value(*value, len)),
        Bound::Columns(columns) => {
            Ok(columns.iter().find(|(_, ty)| *ty == ScalarType::Int).map_or_else(
                || Int64Array::new_null(len),
                |(array, _)| array.slice(rows.start, len).as_primitive::<Int64Type>().clone(),
            ))
        }
        Bound::HourOfMicros(value) => Ok(int(value, rows)?.unary(hour)),
        Bound::CastInt(value) => cast_int(value, rows),
        Bound::Null
        | Bound::Const(_)
        | Bound::DictIn(..)
        | Bound::Eq(..)
        | Bound::And(_)
        | Bound::Or(_) => Ok(Int64Array::new_null(len)),
    }
}

fn cast_int(value: &Bound<'_>, rows: &Range<usize>) -> Result<Int64Array, ArrowError> {
    let len = rows.len();
    if let Bound::Const(value) = value {
        return Ok(match scalar::cast_int(value) {
            Scalar::Int(value) => Int64Array::from_value(value, len),
            _ => Int64Array::new_null(len),
        });
    }
    let mut parts = Vec::new();
    for (side, ty) in sides(value, rows)? {
        let Side::Array(array) = side else { continue };
        let part = match ty {
            ScalarType::Int => array.as_primitive::<Int64Type>().clone(),
            ScalarType::Float => array
                .as_primitive::<arrow_array::types::Float64Type>()
                .iter()
                .map(|value| value.and_then(float_to_int))
                .collect(),
            ScalarType::Str => parse_strings(&array)?,
            ScalarType::Bool | ScalarType::Json => continue,
        };
        parts.push(part);
    }
    Ok(match parts.len() {
        0 => Int64Array::new_null(len),
        1 => parts.swap_remove(0),
        _ => (0..len)
            .map(|row| parts.iter().find(|part| part.is_valid(row)).map(|part| part.value(row)))
            .collect(),
    })
}

/// Parses each string as an `i64`. A dictionary parses each value once.
fn parse_strings(array: &ArrayRef) -> Result<Int64Array, ArrowError> {
    if let DataType::Dictionary(_, _) = array.data_type() {
        let dictionary = array.as_dictionary::<Int32Type>();
        let parsed = parse_strings(dictionary.values())?;
        return Ok(take(&parsed, dictionary.keys(), None)?.as_primitive::<Int64Type>().clone());
    }
    Ok(array.as_string::<i32>().iter().map(|text| text.and_then(parse_int)).collect())
}
