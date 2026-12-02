//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! An exact reference for ordering an integer against a float, built from
//! the float's bits with integer arithmetic only, so it shares no float
//! rounding with the store.

use std::cmp::Ordering;

/// How `int` orders against `float`. A NaN or an infinity sits past every
/// integer on the side its sign bit names.
pub(crate) fn order_exact(int: i64, float: f64) -> Ordering {
    let bits = float.to_bits();
    let negative = bits >> 63 == 1;
    let exponent: i64 = ((bits >> 52) & 0x7ff).try_into().expect("an 11-bit field fits an i64");
    let fraction = bits & ((1 << 52) - 1);
    if exponent == 0x7ff {
        return if negative { Ordering::Greater } else { Ordering::Less };
    }
    let (mantissa, shift) =
        if exponent == 0 { (fraction, -1074) } else { (fraction | 1 << 52, exponent - 1075) };
    // The float's magnitude is `whole` plus a fraction that is nonzero when `fractional` holds.
    let (whole, fractional) = match shift {
        64.. => return if negative { Ordering::Greater } else { Ordering::Less },
        0.. => (i128::from(mantissa) << shift, false),
        ..=-64 => (0, mantissa != 0),
        _ => (i128::from(mantissa >> -shift), mantissa & ((1 << -shift) - 1) != 0),
    };
    let int = i128::from(int);
    let magnitude = if negative { -int } else { int };
    let ordering =
        magnitude.cmp(&whole).then(if fractional { Ordering::Less } else { Ordering::Equal });
    if negative { ordering.reverse() } else { ordering }
}
