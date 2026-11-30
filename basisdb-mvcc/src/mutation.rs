//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Atomic mutations. Each reads a key's value when its entry applies, so
//! writers of one key never race a compare: a hot counter costs one entry per
//! write and no retries. None can fail on its input.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

/// The largest value a key holds.
pub const MAX_VALUE_BYTES: usize = 64 * 1024;

/// How a mutation combines the key's value with its parameter. The integer
/// mutations read both as little-endian unsigned integers as long as the
/// parameter, padding or truncating the value to that length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mutation {
    /// The sum, wrapping at the parameter's width.
    Add,
    /// The larger, or the parameter when the key is absent.
    Max,
    /// The smaller, or the parameter when the key is absent.
    Min,
    /// The value followed by the parameter, unless that passes `MAX_VALUE_BYTES`.
    AppendIfFits,
}

impl Mutation {
    /// The value the key holds after the mutation.
    pub fn apply(self, current: Option<&[u8]>, param: &[u8]) -> Vec<u8> {
        match (self, current) {
            (Self::Max | Self::Min, None) => param.to_vec(),
            (Self::Add, current) => add(&resize(current.unwrap_or_default(), param.len()), param),
            (Self::Max, Some(current)) => pick(resize(current, param.len()), param, Ordering::Less),
            (Self::Min, Some(current)) => {
                pick(resize(current, param.len()), param, Ordering::Greater)
            }
            (Self::AppendIfFits, current) => append(current.unwrap_or_default(), param),
        }
    }
}

fn resize(value: &[u8], len: usize) -> Vec<u8> {
    let mut resized = value.to_vec();
    resized.resize(len, 0);
    resized
}

fn add(value: &[u8], param: &[u8]) -> Vec<u8> {
    let mut carry = 0_u16;
    value
        .iter()
        .zip(param)
        .map(|(left, right)| {
            let sum = u16::from(*left) + u16::from(*right) + carry;
            carry = sum >> 8;
            sum.to_le_bytes()[0]
        })
        .collect()
}

/// The parameter when the value orders as `replace_when` against it, else the value.
fn pick(value: Vec<u8>, param: &[u8], replace_when: Ordering) -> Vec<u8> {
    let little_endian = |bytes: &[u8]| bytes.iter().rev().copied().collect::<Vec<u8>>();
    if little_endian(&value).cmp(&little_endian(param)) == replace_when {
        return param.to_vec();
    }
    value
}

fn append(value: &[u8], param: &[u8]) -> Vec<u8> {
    if value.len() + param.len() > MAX_VALUE_BYTES {
        return value.to_vec();
    }
    [value, param].concat()
}
