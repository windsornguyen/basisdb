//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Applying a transaction: the contract of `basisdb_mvcc::Store::apply`.
//!
//! Puts store relative metadata and the associative mutations store
//! deltas, so the stored versions never depend on a read. Each written
//! key is still read once, because the outcome's events carry the record
//! each write leaves.

use std::sync::atomic::Ordering;

use basisdb_mvcc::txn::check_writes;
use basisdb_mvcc::{Compare, Conflict, Event, Mutation, Op, Response, Txn, TxnOutcome, Value};

use crate::Revision;
use crate::codec::Stored;
use crate::engine::Engine;
use crate::error::Error;
use crate::fold::{Version, step};
use crate::key;
use crate::read::{MEMTABLE, View};
use crate::span::Span;

impl Engine {
    /// Evaluate the compares at the last applied revision, then run the
    /// chosen branch at `version`. Every refusal happens before the first
    /// write, so a refused transaction changes nothing.
    pub async fn apply(&self, version: Revision, txn: Txn) -> Result<TxnOutcome, Error> {
        let _writer = self.inner.writer.lock().await;
        let last = self.applied();
        if version <= last {
            return Err(Conflict::VersionNotIncreasing { version, last }.into());
        }
        check_writes(&txn.success)?;
        check_writes(&txn.failure)?;
        let view = self.inner.view();
        let mut succeeded = true;
        for compare in &txn.compares {
            succeeded &= holds(&view, compare, last).await?;
        }
        let ops = if succeeded { txn.success } else { txn.failure };
        check_atomic(&view, &ops, last).await?;
        let mut events = Vec::new();
        let mut responses = Vec::with_capacity(ops.len());
        for op in ops {
            responses.push(execute(&view, op, version, &mut events).await?);
        }
        // Stable, so the keys one op writes keep their order.
        events.sort_by(|a, b| a.key.cmp(&b.key));
        self.inner.applied.store(version, Ordering::Release);
        Ok(TxnOutcome { succeeded, responses, events })
    }
}

async fn holds(view: &View, compare: &Compare, at: Revision) -> Result<bool, Error> {
    let page = view.scan(&Span::of(&compare.keys), at, usize::MAX).await?;
    if page.kvs.is_empty() {
        return Ok(compare.holds(None));
    }
    Ok(page.kvs.iter().all(|kv| compare.holds(Some((kv.mod_revision, &kv.record)))))
}

/// An atomic mutation needs bytes. A branch writes each key once, so the
/// state at `at` is what every mutation in the branch reads.
async fn check_atomic(view: &View, ops: &[Op], at: Revision) -> Result<(), Error> {
    for op in ops {
        let Op::Atomic { key, .. } = op else { continue };
        let current = view.get(key, at).await?;
        if current.is_some_and(|kv| !matches!(kv.record.value, Value::Bytes(_))) {
            return Err(Conflict::NotBytes { key: key.clone() }.into());
        }
    }
    Ok(())
}

async fn execute(
    view: &View,
    op: Op,
    version: Revision,
    events: &mut Vec<Event>,
) -> Result<Response, Error> {
    match op {
        Op::Put { key, value } => {
            write(view, key, Stored::Value { exact: None, value }, version, events).await?;
            Ok(Response::Put)
        }
        Op::Atomic { key, mutation: Mutation::AppendIfFits, param } => {
            // Its size check depends on the base, so it is never a delta.
            let previous = view.get(&key, version).await?.map(|kv| kv.record);
            let base = match previous.as_ref().map(|record| &record.value) {
                Some(Value::Bytes(bytes)) => Some(bytes.as_slice()),
                _ => None,
            };
            let value = Value::Bytes(Mutation::AppendIfFits.apply(base, &param));
            write(view, key, Stored::Value { exact: None, value }, version, events).await?;
            Ok(Response::Atomic)
        }
        Op::Atomic { key, mutation, param } => {
            let delta = Stored::Delta { mutation, operand: param, folds: 1 };
            write(view, key, delta, version, events).await?;
            Ok(Response::Atomic)
        }
        Op::DeleteRange { keys } => delete(view, &Span::of(&keys), version, events).await,
        Op::Range { keys, limit } => {
            Ok(Response::Range(view.scan(&Span::of(&keys), version, limit).await?))
        }
    }
}

/// Insert one version and record its event.
async fn write(
    view: &View,
    user_key: Vec<u8>,
    stored: Stored,
    version: Revision,
    events: &mut Vec<Event>,
) -> Result<(), Error> {
    let previous = view.get(&user_key, version).await?.map(|kv| kv.record);
    let written = Version { revision: version, stored };
    let record = step(previous, &written).map_err(|reason| Error::corrupt(MEMTABLE, reason))?;
    let stored_key = key::encode(&user_key, version, written.stored.kind());
    view.memtable.insert(stored_key, written.stored.encode());
    events.push(Event { key: user_key, revision: version, record });
    Ok(())
}

/// One tombstone for a single key and one range tombstone for a span, and
/// none when no key in the span is live, since then it hides nothing.
async fn delete(
    view: &View,
    span: &Span,
    version: Revision,
    events: &mut Vec<Event>,
) -> Result<Response, Error> {
    if span.is_empty() {
        return Ok(Response::DeleteRange { deleted: 0 });
    }
    let live = view.scan(span, version, usize::MAX).await?.kvs;
    if live.is_empty() {
        return Ok(Response::DeleteRange { deleted: 0 });
    }
    if span.is_point() {
        let stored_key = key::encode(&span.start, version, key::Kind::Tombstone);
        view.memtable.insert(stored_key, Stored::Tombstone.encode());
    } else {
        view.memtable.insert_range(span.clone(), version);
    }
    let deleted = live.len() as u64;
    events.extend(live.into_iter().map(|kv| Event {
        key: kv.key,
        revision: version,
        record: None,
    }));
    Ok(Response::DeleteRange { deleted })
}
