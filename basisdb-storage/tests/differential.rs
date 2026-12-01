//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Differential test of the engine against the in-memory store.
//!
//! Invariant: every read the engine answers, accepted or refused, equals
//! the answer of `basisdb_mvcc::Store` given the same history, whatever
//! the engine flushed, compacted, swept, restarted from or crashed in.
//!
//! Witness: Hegel drives both through identical transactions, reads at
//! random revisions, pins, watermark raises, flushes, compactions of random
//! windows, sweeps, restarts and crashes at a random write of a flush or
//! compaction. A restart reopens the engine from its manifest alone and
//! replays the log after the manifest's applied revision, as the Raft log
//! would. The store is the oracle: its own model test checks it against a
//! replay of the history. Tiny blocks and a tiny cache make every read
//! cross block boundaries and miss the cache.

#![allow(clippy::needless_pass_by_value, clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::fmt::Display;
use std::ops::Bound;
use std::sync::Arc;

use basisdb_mvcc::{Events, KeyRange, Op, Pin, Store, Txn, TxnOutcome, Version};
use basisdb_storage::{Engine, EngineOptions, EnginePin, Error, Snapshot, Snapshots, Span};
use common::crash::CrashStore;
use common::draw;
use futures_util::TryStreamExt;
use hegel::TestCase;
use hegel::generators as gs;
use object_store::ObjectStore;
use object_store::memory::InMemory;
use object_store::path::Path;

/// A log entry the engine must replay after a restart.
#[derive(Debug, Clone)]
enum Entry {
    Apply { version: Version, txn: Txn, outcome: TxnOutcome },
    Expire { version: Version, span: Span },
    Watermark(Version),
}

/// Errors compare by their sentence: refusals are deterministic, and an
/// engine-only failure differs from every store answer.
fn plain<T, E: Display>(result: Result<T, E>) -> Result<T, String> {
    result.map_err(|error| error.to_string())
}

fn options() -> EngineOptions {
    EngineOptions { block_bytes: 64, cache_bytes: 4096 }
}

fn all() -> KeyRange {
    (Bound::Unbounded, Bound::Unbounded)
}

struct Model {
    runtime: tokio::runtime::Runtime,
    // Pins borrow the store, so the store outlives the test case.
    store: &'static Store,
    objects: Arc<CrashStore>,
    engine: Engine,
    log: Vec<Entry>,
    last: Version,
    watermark: Version,
    pins: Vec<(Pin<'static>, EnginePin)>,
}

impl Model {
    fn new(objects: Arc<dyn ObjectStore>) -> Model {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let objects = Arc::new(CrashStore::new(objects));
        let engine = runtime.block_on(open(&objects)).expect("an empty replica opens");
        Model {
            runtime,
            store: Box::leak(Box::new(Store::new())),
            objects,
            engine,
            log: Vec::new(),
            last: 0,
            watermark: 0,
            pins: Vec::new(),
        }
    }

    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    fn read_version(&self, tc: &TestCase) -> Version {
        match draw::index(tc, 5) {
            0 => draw::version(tc, 0, self.last + 1),
            1 => self.last,
            _ => draw::version(tc, self.watermark, self.last),
        }
    }

    /// Every key at `at` reads the same from both.
    fn check_keys(&self, at: Version, context: &str) {
        for key in draw::KEYS {
            let expected = plain(self.block_on(Snapshots::get(self.store, key, at)));
            let actual = plain(self.block_on(self.engine.reader().get(key, at)));
            assert_eq!(actual, expected, "{context}: get {key:?} at {at}");
        }
    }

    fn check_pins(&self, context: &str) {
        for (pin, engine_pin) in &self.pins {
            let expected = plain(self.block_on(Snapshot::scan(pin, &all(), usize::MAX)));
            let actual = plain(self.block_on(Snapshot::scan(engine_pin, &all(), usize::MAX)));
            assert_eq!(actual, expected, "{context}: pinned scan at {}", pin.version());
        }
    }

    fn check_all(&self, context: &str) {
        self.check_keys(self.last, context);
        self.check_keys(self.watermark, context);
        let expected = plain(self.block_on(Snapshots::events(
            self.store,
            &all(),
            self.watermark + 1..=Version::MAX,
        )));
        let actual = plain(self.block_on(Snapshots::events(
            &self.engine,
            &all(),
            self.watermark + 1..=Version::MAX,
        )));
        assert_eq!(actual, expected, "{context}: every event above the watermark");
        self.check_pins(context);
    }

    /// After a clean commit, only the current manifest stays in `manifests/`.
    fn check_manifests(&self, context: &str) {
        let prefix = Path::from("replica/manifests");
        let listed: Vec<_> =
            self.block_on(self.objects.list(Some(&prefix)).try_collect()).expect("manifests list");
        let sequence = self.engine.manifest().sequence;
        let expected = usize::from(sequence != 0);
        assert_eq!(listed.len(), expected, "{context}: manifests kept");
        if let Some(meta) = listed.first() {
            assert_eq!(
                meta.location.filename().and_then(|name| name.parse::<u64>().ok()),
                Some(sequence),
                "{context}: manifest sequence"
            );
        }
    }

    /// Drop the engine and its pins, reopen from the manifest, then replay
    /// the log entries the manifest does not hold.
    fn restart(&mut self, context: &str, expect_exact: bool) {
        let before = self.engine.manifest().clone();
        self.pins.clear();
        self.objects.disarm();
        let mut engine =
            self.block_on(open(&self.objects)).expect("a replica reopens from its manifest");
        if expect_exact {
            assert_eq!(engine.manifest(), &before, "{context}: manifest after clean restart");
        }
        let applied = engine.reader().applied();
        assert!(applied <= self.last, "{context}: reopened past the log at {applied}");
        if self.watermark <= applied {
            for at in [self.watermark, applied] {
                for key in draw::KEYS {
                    let expected = plain(self.block_on(Snapshots::get(self.store, key, at)));
                    let actual = plain(self.block_on(engine.reader().get(key, at)));
                    assert_eq!(actual, expected, "{context}: reopened get {key:?} at {at}");
                }
            }
        }
        for entry in self.log.clone() {
            match entry {
                Entry::Apply { version, txn, outcome } if version > applied => {
                    let replayed = self
                        .block_on(engine.apply(version, txn, Events::Collect))
                        .expect("a logged entry replays");
                    assert_eq!(replayed, outcome, "{context}: replay at {version}");
                }
                Entry::Expire { version, span } if version > applied => {
                    engine.apply_range_tombstone(version, span).expect("a logged expiry replays");
                }
                Entry::Watermark(below) if below > engine.reader().watermark() => {
                    engine.compact(below).expect("a logged watermark replays");
                }
                _ => {}
            }
        }
        assert_eq!(engine.reader().applied(), self.last, "{context}: applied after replay");
        assert_eq!(
            engine.reader().watermark(),
            self.watermark,
            "{context}: watermark after replay"
        );
        self.engine = engine;
        self.check_all(context);
    }

    fn run_count(&self) -> usize {
        self.engine.manifest().runs.len()
    }

    fn window(&self, tc: &TestCase) -> std::ops::Range<usize> {
        let runs = self.run_count();
        tc.assume(runs > 0);
        let start = draw::index(tc, runs - 1);
        start..start + 1 + draw::index(tc, runs - start - 1)
    }
}

async fn open(objects: &Arc<CrashStore>) -> Result<Engine, Error> {
    let store: Arc<dyn ObjectStore> = objects.clone();
    Engine::open(store, Path::from("replica"), options()).await
}

#[hegel::state_machine]
impl Model {
    /// A scheduled delete has the visibility and events of an ordinary range delete.
    #[rule(weight = 2.0)]
    fn expire(&mut self, tc: TestCase) {
        let keys = draw::range(&tc);
        let span = Span::of(&keys);
        let version = self.last + 1;
        let success = vec![Op::DeleteRange { keys }];
        self.store.apply(version, Txn { success, ..Txn::default() }, Events::Collect).unwrap();
        self.engine.apply_range_tombstone(version, span.clone()).unwrap();
        self.last = version;
        self.log.push(Entry::Expire { version, span });
        self.check_all("after expiry");
    }

    /// Apply one transaction to both. One draw in eight reuses an old
    /// version, which both must refuse.
    #[rule(weight = 5.0)]
    fn apply(&mut self, tc: TestCase) {
        let version = if self.last > 0 && draw::index(&tc, 7) == 0 {
            draw::version(&tc, 1, self.last)
        } else {
            self.last + draw::version(&tc, 1, 3)
        };
        let txn = draw::txn(&tc, self.last);
        let expected = self.store.apply(version, txn.clone(), Events::Collect);
        let actual =
            self.runtime.block_on(self.engine.apply(version, txn.clone(), Events::Collect));
        let (actual, expected) = (plain(actual), plain(expected));
        assert_eq!(actual, expected, "apply at {version}");
        if let Ok(outcome) = expected {
            self.last = version;
            self.log.push(Entry::Apply { version, txn, outcome });
        }
    }

    /// Consecutive writes of one mutation and width to one key, so delta
    /// chains grow long enough to fold.
    #[rule(weight = 1.0)]
    fn burst(&mut self, tc: TestCase) {
        let op = draw::atomic(&tc);
        for _ in 0..2 + draw::index(&tc, 3) {
            let version = self.last + 1;
            let txn = Txn { success: vec![op.clone()], ..Txn::default() };
            let expected = self.store.apply(version, txn.clone(), Events::Collect);
            let actual =
                self.runtime.block_on(self.engine.apply(version, txn.clone(), Events::Collect));
            let (actual, expected) = (plain(actual), plain(expected));
            assert_eq!(actual, expected, "burst apply at {version}");
            // A mutation of a key holding a document is refused, which ends the burst.
            let Ok(outcome) = expected else { return };
            self.last = version;
            self.log.push(Entry::Apply { version, txn, outcome });
        }
    }

    #[rule(weight = 3.0)]
    fn get(&mut self, tc: TestCase) {
        let at = self.read_version(&tc);
        let key = draw::key(&tc);
        let expected = plain(self.block_on(Snapshots::get(self.store, &key, at)));
        assert_eq!(
            plain(self.block_on(self.engine.reader().get(&key, at))),
            expected,
            "get {key:?} at {at}"
        );
    }

    #[rule(weight = 2.0)]
    fn scan(&mut self, tc: TestCase) {
        let (at, keys, limit) = (self.read_version(&tc), draw::range(&tc), draw::limit(&tc));
        let expected = plain(self.block_on(Snapshots::scan(self.store, &keys, at, limit)));
        let actual = plain(self.block_on(Snapshots::scan(&self.engine, &keys, at, limit)));
        assert_eq!(actual, expected, "scan {keys:?} limit {limit} at {at}");
    }

    #[rule(weight = 1.0)]
    fn events(&mut self, tc: TestCase) {
        let start = draw::version(&tc, self.watermark, self.last + 2);
        let end = draw::version(&tc, start.saturating_sub(1), self.last + 2);
        let keys = draw::range(&tc);
        let expected = plain(self.block_on(Snapshots::events(self.store, &keys, start..=end)));
        let actual = plain(self.block_on(Snapshots::events(&self.engine, &keys, start..=end)));
        assert_eq!(actual, expected, "events in {keys:?} at {start}..={end}");
    }

    #[rule(weight = 1.0)]
    fn pin(&mut self, tc: TestCase) {
        let at = self.read_version(&tc);
        let expected = Snapshots::pin(self.store, at);
        let actual = self.engine.reader().pin(at);
        assert_eq!(
            actual.as_ref().err().map(ToString::to_string),
            expected.as_ref().err().map(ToString::to_string),
            "pin {at}"
        );
        if let (Ok(pin), Ok(engine_pin)) = (expected, actual) {
            self.pins.push((pin, engine_pin));
        }
    }

    #[rule(weight = 1.0)]
    fn unpin(&mut self, tc: TestCase) {
        tc.assume(!self.pins.is_empty());
        self.pins.swap_remove(draw::index(&tc, self.pins.len() - 1));
    }

    #[rule(weight = 2.0)]
    fn pinned_read(&mut self, tc: TestCase) {
        tc.assume(!self.pins.is_empty());
        let (pin, engine_pin) = &self.pins[draw::index(&tc, self.pins.len() - 1)];
        let (keys, limit) = (draw::range(&tc), draw::limit(&tc));
        let expected = plain(self.block_on(Snapshot::scan(pin, &keys, limit)));
        let actual = plain(self.block_on(Snapshot::scan(engine_pin, &keys, limit)));
        assert_eq!(actual, expected, "pinned scan {keys:?} at {}", pin.version());
        let expected = plain(self.block_on(Snapshot::count(pin, &keys)));
        assert_eq!(
            plain(self.block_on(Snapshot::count(engine_pin, &keys))),
            expected,
            "pinned count"
        );
    }

    /// Raise the watermark. Sometimes below it or past the last version,
    /// which both must refuse.
    #[rule(weight = 1.0)]
    fn watermark(&mut self, tc: TestCase) {
        let below = match draw::index(&tc, 5) {
            0 => draw::version(&tc, 0, self.last + 1),
            _ => draw::version(&tc, self.watermark, self.last),
        };
        let expected = plain(self.store.compact(below));
        assert_eq!(plain(self.engine.compact(below)), expected, "watermark {below}");
        if expected.is_ok() {
            self.watermark = below;
            self.log.push(Entry::Watermark(below));
        }
    }

    /// Flush through a revision between the last flush and the last apply.
    #[rule(weight = 2.0)]
    fn flush(&mut self, tc: TestCase) {
        let flushed = self.engine.manifest().applied;
        let through = draw::version(&tc, flushed, self.last);
        self.runtime.block_on(self.engine.flush(through)).expect("a flush in range succeeds");
        self.check_manifests("after flush");
        self.check_all("after flush");
    }

    #[rule(weight = 2.0)]
    fn compact_runs(&mut self, tc: TestCase) {
        let window = self.window(&tc);
        self.runtime
            .block_on(self.engine.compact_runs(window.clone()))
            .expect("a compaction succeeds");
        self.check_manifests("after compact_runs");
        self.check_all(&format!("after compacting {window:?}"));
    }

    #[rule(weight = 1.0)]
    fn compact_tiered(&mut self, _tc: TestCase) {
        self.runtime.block_on(self.engine.compact_tiered()).expect("the tiered policy succeeds");
        self.check_all("after the tiered policy");
    }

    #[rule(weight = 1.0)]
    fn sweep(&mut self, _tc: TestCase) {
        self.runtime.block_on(self.engine.sweep()).expect("a sweep succeeds");
        self.check_pins("after sweep");
    }

    #[rule(weight = 1.0)]
    fn restart_rule(&mut self, _tc: TestCase) {
        self.restart("after restart", true);
    }

    /// Freeze and run writes are invisible to a restarting replica until install.
    #[rule(weight = 1.0)]
    fn crash_before_install(&mut self, tc: TestCase) {
        let flushed = self.engine.manifest().applied;
        let through = draw::version(&tc, flushed, self.last);
        let frozen = self.engine.freeze_flush(through).expect("freeze succeeds");
        if tc.draw(gs::booleans()) {
            drop(self.runtime.block_on(frozen.write()).expect("run write succeeds"));
        }
        self.restart("after freeze or write, before install", true);
    }

    /// Crash at a random write of a flush or a compaction, then restart.
    #[rule(weight = 1.0)]
    fn crash(&mut self, tc: TestCase) {
        let writes = draw::version(&tc, 0, 4);
        let compacting = self.run_count() > 0 && tc.draw(gs::booleans());
        let window = if compacting { Some(self.window(&tc)) } else { None };
        let flushed = self.engine.manifest().applied;
        let through = draw::version(&tc, flushed, self.last);
        self.objects.arm(writes);
        let _ = match window {
            Some(window) => self.runtime.block_on(self.engine.compact_runs(window)),
            None => self.runtime.block_on(self.engine.flush(through)),
        };
        self.restart(&format!("after a crash at write {writes}"), false);
    }
}

#[hegel::test]
fn engine_matches_the_store_in_memory(tc: TestCase) {
    hegel::stateful::machine(Model::new(Arc::new(InMemory::new()))).steps(100).run(tc);
}

#[hegel::test]
fn engine_matches_the_store_on_local_disk(tc: TestCase) {
    let directory = tempfile::tempdir().unwrap();
    let local = object_store::local::LocalFileSystem::new_with_prefix(directory.path()).unwrap();
    hegel::stateful::machine(Model::new(Arc::new(local))).steps(100).run(tc);
}
