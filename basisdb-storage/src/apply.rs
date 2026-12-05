//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Applying a transaction: the contract of `basisdb_mvcc::Store::apply`.
//!
//! Puts store relative metadata and the associative mutations store
//! deltas, so the stored versions never depend on a read. A written key is
//! read on apply only when the caller asks for events.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use basisdb_mvcc::txn::{check_refs, check_writes, needs_resolution, resolve_op};
use basisdb_mvcc::{
    Compare, Conflict, Event, Events, MAX_RESULT_BYTES, Mutation, Op, Response, Txn, TxnOutcome,
    Value,
};

use crate::Revision;
use crate::codec::Stored;
use crate::engine::Engine;
use crate::error::Error;
use crate::fold::{Version, step};
use crate::key;
use crate::memtable::Memtable;
use crate::read::{MEMTABLE, View};
use crate::span::Span;

impl Engine {
    /// Evaluate the compares at the last applied revision, then run the
    /// chosen branch at `version`. Every refusal happens before the first
    /// write, so a refused transaction changes nothing.
    pub async fn apply(
        &mut self,
        version: Revision,
        txn: Txn,
        events: Events,
    ) -> Result<TxnOutcome, Error> {
        let last = self.check_apply_version(version)?;
        check_refs(&txn.success)?;
        check_refs(&txn.failure)?;
        check_writes(&txn.success)?;
        check_writes(&txn.failure)?;
        let view = self.shared.view();
        let mut succeeded = true;
        for compare in &txn.compares {
            succeeded &= holds(&view, compare, last).await?;
        }
        let ops = if succeeded { txn.success } else { txn.failure };
        let (ops, replies) = if needs_resolution(&ops) {
            let mut resolved = Vec::with_capacity(ops.len());
            let mut replies = Vec::with_capacity(ops.len());
            for op in ops {
                let current = if let Some(key) = op.resolution_input() {
                    view.get(key, last).await?.map(|kv| kv.record.value)
                } else {
                    None
                };
                let (op, reply) = resolve_op(op, current.as_ref(), &replies)?;
                resolved.push(op);
                replies.push(reply);
            }
            check_writes(&resolved)?;
            (resolved, replies)
        } else {
            (ops, Vec::new())
        };
        check_atomic(&view, &ops, last).await?;
        // The branch writes a staging memtable that its own reads see, so a
        // cancelled apply leaves the shared memtable untouched.
        let staging = Arc::new(Memtable::default());
        let mut memtables = vec![staging.clone()];
        memtables.extend(view.memtables.iter().cloned());
        let staged = View { memtables, runs: view.runs.clone() };
        let mut written = match events {
            Events::Collect => Some(Vec::new()),
            Events::Skip => None,
        };
        let mut responses = Vec::with_capacity(ops.len());
        let mut replies = replies.into_iter();
        let mut budget = MAX_RESULT_BYTES;
        for op in ops {
            let response = execute(&staged, op, version, &mut written, &mut budget).await?;
            responses.push(replies.next().flatten().unwrap_or(response));
        }
        staging.copy_into(view.active());
        self.shared.applied.store(version, Ordering::Release);
        let mut events = written.unwrap_or_default();
        // Stable, so the keys one op writes keep their order.
        events.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(TxnOutcome { succeeded, responses, events })
    }

    /// Apply a committed range tombstone without reading the covered keys.
    /// Historical event reads expand it into per-key deletes on demand.
    pub fn apply_range_tombstone(&mut self, version: Revision, span: Span) -> Result<(), Error> {
        self.check_apply_version(version)?;
        if !span.is_empty() {
            self.active().insert_range(span, version);
        }
        self.shared.applied.store(version, Ordering::Release);
        Ok(())
    }

    fn check_apply_version(&self, version: Revision) -> Result<Revision, Error> {
        self.check_writer()?;
        let last = self.reader().applied();
        if version <= last {
            return Err(Conflict::VersionNotIncreasing { version, last }.into());
        }
        Ok(last)
    }
}

async fn holds(view: &View, compare: &Compare, at: Revision) -> Result<bool, Error> {
    let page = view.scan(&Span::of(&compare.keys), at, usize::MAX).await?;
    if page.kvs.is_empty() {
        return Ok(compare.holds(None)?);
    }
    let mut held = true;
    for kv in &page.kvs {
        held &= compare.holds(Some((kv.mod_revision, &kv.record)))?;
    }
    Ok(held)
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
    events: &mut Option<Vec<Event>>,
    budget: &mut usize,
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
        Op::CounterAdd { .. }
        | Op::PutRef { .. }
        | Op::JsonUpdate { .. }
        | Op::PutRefPatched { .. } => unreachable!("operations were resolved"),
        Op::DeleteRange { keys } => delete(view, &Span::of(&keys), version, events).await,
        Op::Range { keys, limit } => {
            let span = Span::of(&keys);
            Ok(Response::Range(view.scan_within(&span, version, limit, budget).await?))
        }
    }
}

/// Insert one version and record its event when asked.
async fn write(
    view: &View,
    user_key: Vec<u8>,
    stored: Stored,
    version: Revision,
    events: &mut Option<Vec<Event>>,
) -> Result<(), Error> {
    let encoded_key = key::encode(&user_key, version, stored.kind());
    let encoded_value = stored.encode();
    if let Some(events) = events {
        let previous = view.get(&user_key, version).await?.map(|kv| kv.record);
        let written = Version { revision: version, stored };
        let record = step(previous, &written).map_err(|reason| Error::corrupt(MEMTABLE, reason))?;
        events.push(Event { key: user_key, revision: version, record });
    }
    view.active().insert(encoded_key, encoded_value);
    Ok(())
}

/// One tombstone for a single key and one range tombstone for a span, and
/// none when no key in the span is live, since then it hides nothing.
async fn delete(
    view: &View,
    span: &Span,
    version: Revision,
    events: &mut Option<Vec<Event>>,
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
        view.active().insert(stored_key, Stored::Tombstone.encode());
    } else {
        view.active().insert_range(span.clone(), version);
    }
    let deleted = live.len() as u64;
    if let Some(events) = events {
        events.extend(live.into_iter().map(|kv| Event {
            key: kv.key,
            revision: version,
            record: None,
        }));
    }
    Ok(Response::DeleteRange { deleted })
}
