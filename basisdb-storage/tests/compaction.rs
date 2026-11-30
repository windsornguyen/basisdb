//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Invariant: no flush grouping, compaction grouping or watermark changes a
//! read at or above the watermark (`spec/01-mvcc.md`, Folding is invisible,
//! Range deletes and No resurrection).
//!
//! Witness: Hegel draws a history over a few keys, applies it to the engine
//! and the in-memory store, flushes at random points, then merges random
//! windows of runs at random watermarks. Every get, scan and event at or
//! above the watermark must equal sequential application in the store,
//! version counts and create revisions included. One history is deltas of
//! mixed mutations and widths, often appends onto a value near the size
//! limit, so an append can stop fitting and a fold without its base in the
//! window must keep sequential semantics. The other is puts under wide,
//! overlapping range deletes, so fragments cut, tombstones hide whole runs
//! and windows hold a tombstone's own run or only the runs below it.

#![allow(clippy::needless_pass_by_value, clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::ops::Bound;
use std::sync::Arc;

use basisdb_mvcc::{Events, KeyRange, MAX_VALUE_BYTES, Mutation, Op, Store, Txn, Value, Version};
use basisdb_storage::{Engine, EngineOptions, Snapshots, Span};
use common::draw::index;
use hegel::TestCase;
use hegel::generators as gs;
use object_store::memory::InMemory;
use object_store::path::Path;

const KEYS: [&[u8]; 3] = [b"a", b"b", b"c"];

fn all() -> KeyRange {
    (Bound::Unbounded, Bound::Unbounded)
}

fn key(tc: &TestCase) -> Vec<u8> {
    KEYS[index(tc, KEYS.len() - 1)].to_vec()
}

/// Mostly appends of one width per history onto a value at most two
/// widths under the limit, where sequential appends and one folded append
/// disagree about fitting.
fn delta(tc: &TestCase, width: usize) -> Op {
    let key = KEYS[0].to_vec();
    match index(tc, 9) {
        0 => Op::Put { key, value: Value::Bytes(vec![7; MAX_VALUE_BYTES - index(tc, 2 * width)]) },
        1 => Op::Put { key, value: Value::Bytes(vec![1; index(tc, 2)]) },
        2 => Op::DeleteRange { keys: (Bound::Included(key.clone()), Bound::Included(key)) },
        _ => {
            let mutations = [
                Mutation::AppendIfFits,
                Mutation::AppendIfFits,
                Mutation::AppendIfFits,
                Mutation::AppendIfFits,
                Mutation::Add,
                Mutation::Max,
                Mutation::Min,
            ];
            let param = (0..width).map(|_| tc.draw(gs::integers::<u8>())).collect();
            Op::Atomic { key, mutation: mutations[index(tc, 6)], param }
        }
    }
}

fn range_delete(tc: &TestCase) -> Op {
    match index(tc, 3) {
        0 | 1 => Op::Put {
            key: key(tc),
            value: Value::Int(tc.draw(gs::integers::<i64>().min_value(0).max_value(3))),
        },
        2 => Op::DeleteRange { keys: (Bound::Included(key(tc)), Bound::Excluded(key(tc))) },
        _ => Op::DeleteRange { keys: all() },
    }
}

async fn check(engine: &Engine, reference: &Store, watermark: Version, writes: Version) {
    let reader = engine.reader();
    for at in watermark..=writes {
        for key in KEYS {
            assert_eq!(
                reader.get(key, at).await.unwrap(),
                reference.get(key, at).unwrap(),
                "get {key:?} at {at}"
            );
        }
        let expected = reference.scan(&all(), at, usize::MAX).unwrap();
        assert_eq!(
            reader.scan(&Span::all(), at, usize::MAX).await.unwrap(),
            expected,
            "scan at {at}"
        );
    }
    let expected = Snapshots::events(reference, &all(), watermark + 1..=writes).await.unwrap();
    assert_eq!(
        reader.events(&Span::all(), watermark + 1..=writes).await.unwrap(),
        expected,
        "events"
    );
}

fn engine_options() -> EngineOptions {
    EngineOptions { block_bytes: 64, cache_bytes: 1 << 20 }
}

/// Apply `op`'s writes at `versions` to both, flushing at random points.
async fn apply(
    tc: &TestCase,
    engine: &mut Engine,
    reference: &Store,
    versions: std::ops::RangeInclusive<Version>,
    op: impl Fn(&TestCase) -> Op,
) {
    for version in versions {
        let txn = Txn { success: vec![op(tc)], ..Txn::default() };
        let expected = reference.apply(version, txn.clone(), Events::Collect).unwrap();
        assert_eq!(
            engine.apply(version, txn, Events::Collect).await.unwrap(),
            expected,
            "apply at {version}"
        );
        if index(tc, 1) == 0 {
            engine.flush(version).await.unwrap();
        }
    }
}

/// Merge random windows at random watermarks, checking every read after
/// each. With `spare_oldest`, a window never holds the oldest run, so the
/// window lacks the base the oldest run holds.
async fn compact(
    tc: &TestCase,
    engine: &mut Engine,
    reference: &Store,
    writes: Version,
    spare_oldest: bool,
) {
    let mut watermark = 0;
    for _ in 0..=index(tc, 3) {
        watermark = common::draw::version(tc, watermark, writes);
        reference.compact(watermark).unwrap();
        engine.compact(watermark).unwrap();
        let runs = engine.manifest().runs.len();
        let eligible = if spare_oldest && runs > 1 { runs - 1 } else { runs };
        // A compaction can leave no run when every version it held is gone.
        if eligible > 0 {
            let start = index(tc, eligible - 1);
            engine.compact_runs(start..start + 1 + index(tc, eligible - start - 1)).await.unwrap();
        }
        check(engine, reference, watermark, writes).await;
    }
}

async fn open() -> Engine {
    Engine::open(Arc::new(InMemory::new()), Path::from("replica"), engine_options()).await.unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

/// The base is a value near the limit, alone in the oldest run, so windows
/// above it fold deltas with no base to resolve against.
#[hegel::test]
fn folding_deltas_changes_no_read(tc: TestCase) {
    runtime().block_on(async {
        let (mut engine, reference) = (open().await, Store::new());
        let width = 1 + index(&tc, 1);
        let base = |tc: &TestCase| Op::Put {
            key: KEYS[0].to_vec(),
            value: Value::Bytes(vec![7; MAX_VALUE_BYTES - index(tc, 2 * width)]),
        };
        apply(&tc, &mut engine, &reference, 1..=1, base).await;
        engine.flush(1).await.unwrap();
        let writes = 4 + index(&tc, 16) as Version;
        apply(&tc, &mut engine, &reference, 2..=writes, |tc| delta(tc, width)).await;
        engine.flush(writes).await.unwrap();
        compact(&tc, &mut engine, &reference, writes, tc.draw(gs::booleans())).await;
    });
}

#[hegel::test]
fn range_deletes_hide_the_same_versions_in_every_grouping(tc: TestCase) {
    runtime().block_on(async {
        let (mut engine, reference) = (open().await, Store::new());
        let writes = 2 + index(&tc, 18) as Version;
        apply(&tc, &mut engine, &reference, 1..=writes, range_delete).await;
        engine.flush(writes).await.unwrap();
        compact(&tc, &mut engine, &reference, writes, false).await;
    });
}
