//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Folding a key's versions into the record a read sees
//! (`spec/01-mvcc.md`, Blind Deltas).

use basisdb_mvcc::{KeyValue, Mutation, Record, Value};

use crate::Revision;
use crate::codec::Stored;
use crate::error::Corruption;

/// One version of one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Version {
    pub(crate) revision: Revision,
    pub(crate) stored: Stored,
}

/// The record after `version` applies onto `below`, the record of the
/// versions beneath it, `None` when they leave the key absent.
pub(crate) fn step(below: Option<Record>, version: &Version) -> Result<Option<Record>, Corruption> {
    let revision = version.revision;
    Ok(match &version.stored {
        Stored::Tombstone => None,
        Stored::Value { exact: Some((create, count)), value } => {
            Some(Record { value: value.clone(), create_revision: *create, version: *count })
        }
        Stored::Value { exact: None, value } => Some(match below {
            Some(old) => Record {
                value: value.clone(),
                create_revision: old.create_revision,
                version: old.version + 1,
            },
            None => Record { value: value.clone(), create_revision: revision, version: 1 },
        }),
        Stored::Delta { mutation, operand, folds } => {
            Some(apply_delta(below, *mutation, operand, *folds, revision)?)
        }
    })
}

fn apply_delta(
    below: Option<Record>,
    mutation: Mutation,
    operand: &[u8],
    folds: u64,
    revision: Revision,
) -> Result<Record, Corruption> {
    let base = match below.as_ref().map(|record| &record.value) {
        Some(Value::Bytes(bytes)) => Some(bytes.as_slice()),
        _ => None,
    };
    let value = Value::Bytes(mutation.apply(base, operand));
    match below {
        Some(old) => {
            Ok(Record { value, create_revision: old.create_revision, version: old.version + folds })
        }
        // A fold of several writes keeps its oldest member beneath it, so
        // only a single write can be a key's creating write.
        None if folds == 1 => Ok(Record { value, create_revision: revision, version: 1 }),
        None => Err(Corruption::FoldedDeltaWithoutBase { folds }),
    }
}

/// What a read sees from `chain`, a key's visible versions newest first,
/// ending at a base or where nothing older is visible.
pub(crate) fn fold(key: &[u8], chain: &[Version]) -> Result<Option<KeyValue>, Corruption> {
    let Some(newest) = chain.first() else { return Ok(None) };
    let mut record = None;
    for version in chain.iter().rev() {
        record = step(record, version)?;
    }
    Ok(record.map(|record| KeyValue { key: key.to_vec(), mod_revision: newest.revision, record }))
}

/// One delta equal to `older` then `newer`. Deltas fold only when they
/// share a mutation and a width, and only for mutations whose combine is
/// associative.
pub(crate) fn combine(newer: &Stored, older: &Stored) -> Option<Stored> {
    let (
        Stored::Delta { mutation, operand: x, folds: m },
        Stored::Delta { mutation: other, operand: y, folds: n },
    ) = (newer, older)
    else {
        return None;
    };
    if mutation != other || x.len() != y.len() || *mutation == Mutation::AppendIfFits {
        return None;
    }
    Some(Stored::Delta { mutation: *mutation, operand: mutation.apply(Some(y), x), folds: m + n })
}
