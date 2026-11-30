//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! What each plan operator does to one value. The reference interpreter
//! applies these row by row. The columnar executor folds constants with them
//! and must agree with them on every array.

use crate::plan::Scalar;

const MICROS_PER_HOUR: i64 = 3_600_000_000;
const HOURS_PER_DAY: i64 = 24;

/// `i64::MAX as f64` rounds up to 2^63, which is out of range.
const I64_UPPER_AS_F64: f64 = 9_223_372_036_854_775_808.0;

/// SQL equality. Floats compare by `f64::total_cmp`, as Arrow's kernels do.
pub(crate) fn equal(a: &Scalar, b: &Scalar) -> Scalar {
    match (a, b) {
        (Scalar::Bool(a), Scalar::Bool(b)) => Scalar::Bool(a == b),
        (Scalar::Int(a), Scalar::Int(b)) => Scalar::Bool(a == b),
        (Scalar::Float(a), Scalar::Float(b)) => Scalar::Bool(a.total_cmp(b).is_eq()),
        (Scalar::Str(a), Scalar::Str(b)) => Scalar::Bool(a == b),
        _ => Scalar::Null,
    }
}

/// Three-valued AND: `false` wins over `Null`, which wins over `true`.
pub(crate) fn and(terms: impl Iterator<Item = Scalar>) -> Scalar {
    let mut result = Scalar::Bool(true);
    for term in terms {
        match term {
            Scalar::Bool(true) => {}
            Scalar::Bool(false) => return Scalar::Bool(false),
            _ => result = Scalar::Null,
        }
    }
    result
}

/// Three-valued OR: `true` wins over `Null`, which wins over `false`.
pub(crate) fn or(terms: impl Iterator<Item = Scalar>) -> Scalar {
    let mut result = Scalar::Bool(false);
    for term in terms {
        match term {
            Scalar::Bool(true) => return Scalar::Bool(true),
            Scalar::Bool(false) => {}
            _ => result = Scalar::Null,
        }
    }
    result
}

pub(crate) fn cast_int(value: &Scalar) -> Scalar {
    match value {
        Scalar::Int(value) => Scalar::Int(*value),
        Scalar::Str(text) => parse_int(text).map_or(Scalar::Null, Scalar::Int),
        Scalar::Float(value) => float_to_int(*value).map_or(Scalar::Null, Scalar::Int),
        Scalar::Null | Scalar::Bool(_) => Scalar::Null,
    }
}

pub(crate) fn parse_int(text: &str) -> Option<i64> {
    text.parse().ok()
}

pub(crate) fn float_to_int(value: f64) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation, reason = "the value is integral and in range")]
    (value.fract() == 0.0 && (-I64_UPPER_AS_F64..I64_UPPER_AS_F64).contains(&value))
        .then_some(value as i64)
}

pub(crate) fn hour_of_micros(value: &Scalar) -> Scalar {
    match value {
        Scalar::Int(micros) => Scalar::Int(hour(*micros)),
        _ => Scalar::Null,
    }
}

pub(crate) fn hour(micros: i64) -> i64 {
    micros.div_euclid(MICROS_PER_HOUR).rem_euclid(HOURS_PER_DAY)
}

/// `Int` minus `Int`, or `Null` on any other input or on overflow.
pub(crate) fn sub(a: &Scalar, b: &Scalar) -> Scalar {
    match (a, b) {
        (Scalar::Int(a), Scalar::Int(b)) => a.checked_sub(*b).map_or(Scalar::Null, Scalar::Int),
        _ => Scalar::Null,
    }
}

/// `Int` divided by a nonzero constant, truncating.
pub(crate) fn div_int(a: &Scalar, divisor: i64) -> Scalar {
    match a {
        Scalar::Int(a) => a.checked_div(divisor).map_or(Scalar::Null, Scalar::Int),
        _ => Scalar::Null,
    }
}
