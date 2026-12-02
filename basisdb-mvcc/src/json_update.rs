//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Guarded scalar updates to JSON objects stored as bytes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use serde_json::value::{RawValue, to_raw_value};

use crate::{Conflict, MAX_VALUE_BYTES, Value};

type Fields = BTreeMap<String, Box<RawValue>>;

/// A check treats a missing field as its expected default only when requested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonCheck {
    pub field: String,
    pub value: Vec<u8>,
    pub allow_missing: bool,
}

/// An unsigned field whose value is raised up to a supplied floor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonMaximum {
    pub field: String,
    pub floor: u64,
}

/// Update a JSON object without changing unrelated fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonUpdate {
    pub checks: Vec<JsonCheck>,
    pub counter: String,
    pub delta: u64,
    pub limit: Option<u64>,
    pub maximum: Option<JsonMaximum>,
    pub set: Vec<u8>,
}

impl JsonUpdate {
    /// Reject malformed or overlapping edits without consulting stored state.
    pub fn valid(&self) -> bool {
        self.set_fields().is_some_and(|set| self.valid_fields(&set))
            && self.checks.iter().all(|check| {
                !check.field.is_empty()
                    && serde_json::from_slice::<Json>(&check.value).is_ok_and(|value| {
                        value.is_null()
                            || value.is_boolean()
                            || value.is_number()
                            || value.is_string()
                    })
            })
    }

    fn valid_fields(&self, set: &Fields) -> bool {
        !self.counter.is_empty()
            && !set.contains_key(&self.counter)
            && self.maximum.as_ref().is_none_or(|max| {
                !max.field.is_empty() && max.field != self.counter && !set.contains_key(&max.field)
            })
    }

    fn set_fields(&self) -> Option<Fields> {
        if self.set.is_empty() {
            return Some(Fields::new());
        }
        serde_json::from_slice(&self.set).ok()
    }

    /// Apply the edit to a byte value containing a JSON object.
    pub fn apply(
        &self,
        key: &[u8],
        current: Option<&Value>,
    ) -> Result<(Value, u64, Option<u64>), Conflict> {
        let invalid = || Conflict::InvalidJson { key: key.to_vec() };
        let rejected = || Conflict::JsonGuardFailed { key: key.to_vec() };
        let set = self.set_fields().filter(|set| self.valid_fields(set)).ok_or_else(invalid)?;
        let bytes = match current {
            None => return Err(rejected()),
            Some(Value::Bytes(bytes)) => bytes,
            Some(_) => return Err(invalid()),
        };
        let mut fields: Fields = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        for check in &self.checks {
            let expected = serde_json::from_slice::<Json>(&check.value).map_err(|_| invalid())?;
            if !fields.get(&check.field).map_or(check.allow_missing, |value| {
                serde_json::from_str::<Json>(value.get()).is_ok_and(|actual| actual == expected)
            }) {
                return Err(rejected());
            }
        }
        let old = fields.get(&self.counter).ok_or_else(invalid)?;
        let (counter, quoted) = counter_value(old).ok_or_else(invalid)?;
        let counter = counter
            .checked_add(self.delta)
            .filter(|counter| self.limit.is_none_or(|limit| *counter <= limit))
            .ok_or_else(|| Conflict::CounterOverflow { key: key.to_vec() })?;
        let maximum = if let Some(max) = &self.maximum {
            let previous = fields
                .get(&max.field)
                .map_or(Some(0), |value| serde_json::from_str::<u64>(value.get()).ok())
                .ok_or_else(invalid)?;
            let value = previous.max(max.floor);
            fields.insert(max.field.clone(), to_raw_value(&value).map_err(|_| invalid())?);
            Some(value)
        } else {
            None
        };
        let raw = if quoted { to_raw_value(&counter.to_string()) } else { to_raw_value(&counter) };
        fields.insert(self.counter.clone(), raw.map_err(|_| invalid())?);
        fields.extend(set);
        let bytes = serde_json::to_vec(&fields).map_err(|_| invalid())?;
        if bytes.len() > MAX_VALUE_BYTES {
            return Err(Conflict::JsonTooLarge { key: key.to_vec() });
        }
        Ok((Value::Bytes(bytes), counter, maximum))
    }
}

/// A counter may use a JSON number or a canonical decimal string.
fn counter_value(value: &RawValue) -> Option<(u64, bool)> {
    if let Ok(number) = serde_json::from_str::<u64>(value.get()) {
        return Some((number, false));
    }
    let literal: String = serde_json::from_str(value.get()).ok()?;
    let number: u64 = literal.parse().ok()?;
    (number.to_string() == literal).then_some((number, true))
}
