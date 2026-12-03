//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

#![allow(dead_code)]

//! Bootstrap and refresh the directory from its own Raft group.

use std::ops::Bound::{Excluded, Included};
use std::time::Duration;

use basisdb_mvcc::{Compare, CompareResult, Op, Target, Txn, Value};
use basisdb_storage::Snapshot;
use connectrpc::{ConnectError, ErrorCode};
use tokio::time::{self, MissedTickBehavior};

use crate::command::{KvApplyResult, KvCommand, storage_error};
use crate::directory::{Descriptor, Directory, META_PREFIX, descriptor_key};
use crate::range::{META_RANGE, RangeId, Ranges};
use crate::txn::{Report, TxnCommand};

fn bootstrap(initial: &Directory) -> Result<KvCommand, ConnectError> {
    let success = initial
        .descriptors()
        .map(|descriptor| {
            let key = descriptor_key(descriptor.span.end.as_deref());
            let value = postcard::to_stdvec(descriptor)
                .map_err(|error| ConnectError::internal(format!("encoding descriptor: {error}")))?;
            Ok(Op::Put { key, value: Value::Bytes(value) })
        })
        .collect::<Result<Vec<_>, ConnectError>>()?;
    // The unbounded descriptor exists in every valid layout, so bootstrap
    // proposals from different leaders still contend on one fixed key.
    let last = descriptor_key(None);
    let absent = Compare {
        keys: (Included(last.clone()), Included(last)),
        target: Target::Create(0),
        result: CompareResult::Equal,
    };
    Ok(write(absent, success))
}

fn write(compare: Compare, success: Vec<Op>) -> KvCommand {
    let reports = vec![Report::default(); success.len()];
    KvCommand::Txn {
        client_id: 0,
        sequence: 0,
        txn: TxnCommand {
            txn: Txn { compares: vec![compare], success, failure: Vec::new() },
            success: reports,
            failure: Vec::new(),
        },
    }
}

/// Invalidate cached routes without changing which data runtime owns the keys.
/// The compare prevents concurrent callers from losing an accepted bump.
pub(crate) async fn bump_generation(
    ranges: &Ranges,
    id: RangeId,
    expected: u64,
) -> Result<u64, ConnectError> {
    if id == META_RANGE || expected == 0 {
        return Err(ConnectError::invalid_argument("a data range and its generation are required"));
    }
    let range = ranges.get(id).ok_or_else(|| ConnectError::not_found("data range not found"))?;
    let meta =
        ranges.meta().ok_or_else(|| ConnectError::unavailable("metadata range is absent"))?;
    meta.runtime.read_index().await?;
    let key = descriptor_key(range.span.end.as_deref());
    let store = meta.state.read().await.read_store();
    let pin = store.pin(store.applied()).map_err(storage_error)?;
    let record = pin
        .get(&key)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| ConnectError::unavailable("range directory is not ready"))?;
    let mut descriptor = decode_descriptor(&record.key, record.record.value)?;
    if descriptor.id != id || descriptor.span != range.span {
        return Err(ConnectError::failed_precondition("local range differs from its descriptor"));
    }
    if descriptor.generation != expected {
        return Err(ConnectError::aborted("range generation changed"));
    }
    descriptor.generation = expected
        .checked_add(1)
        .ok_or_else(|| ConnectError::failed_precondition("range generation exhausted"))?;
    let compare = Compare {
        keys: (Included(key.clone()), Included(key.clone())),
        target: Target::Mod(record.mod_revision),
        result: CompareResult::Equal,
    };
    let value = postcard::to_stdvec(&descriptor)
        .map_err(|error| ConnectError::internal(format!("encoding descriptor: {error}")))?;
    match meta
        .runtime
        .propose(write(compare, vec![Op::Put { key, value: Value::Bytes(value) }]))
        .await?
    {
        KvApplyResult::Txn(response) if response.succeeded => Ok(descriptor.generation),
        KvApplyResult::Txn(_) => Err(ConnectError::aborted("range generation changed")),
        _ => Err(ConnectError::internal("metadata transaction result mismatch")),
    }
}

fn decode_descriptor(key: &[u8], value: Value) -> Result<Descriptor, ConnectError> {
    let Value::Bytes(bytes) = value else {
        return Err(ConnectError::internal("metadata descriptor is not bytes"));
    };
    let descriptor: Descriptor = postcard::from_bytes(&bytes)
        .map_err(|error| ConnectError::internal(format!("decoding descriptor: {error}")))?;
    if key != descriptor_key(descriptor.span.end.as_deref()) {
        return Err(ConnectError::internal("descriptor key differs from its end key"));
    }
    Ok(descriptor)
}

/// Install only complete committed views. A fresh cluster waits for the
/// metadata group to commit its initial directory before it routes keys.
pub(crate) async fn run(ranges: &Ranges) -> Result<(), ConnectError> {
    let Some(meta) = ranges.meta() else { return Ok(()) };
    let mut ticks = time::interval(Duration::from_millis(100));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut installed = 0;
    loop {
        ticks.tick().await;
        let store = meta.state.read().await.read_store();
        let revision = store.applied();
        if revision == 0 {
            if meta.runtime.progress().is_leader
                && let Err(error) = meta.runtime.propose(bootstrap(ranges.bootstrap())?).await
            {
                if error.code == ErrorCode::InvalidArgument {
                    return Err(error);
                }
                tracing::debug!(%error, "metadata bootstrap will retry");
            }
            continue;
        }
        if revision <= installed {
            continue;
        }
        let pin = store.pin(revision).map_err(storage_error)?;
        let page = pin
            .scan(&(Included(META_PREFIX.to_vec()), Excluded(b"meta0".to_vec())), usize::MAX)
            .await
            .map_err(storage_error)?;
        let descriptors = page
            .kvs
            .into_iter()
            .map(|entry| decode_descriptor(&entry.key, entry.record.value))
            .collect::<Result<Vec<_>, _>>()?;
        let directory = Directory::new(descriptors)
            .map_err(|error| ConnectError::internal(error.to_string()))?;
        ranges.install_directory(directory)?;
        installed = revision;
    }
}
