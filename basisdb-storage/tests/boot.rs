//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Lazy run loading and manifest pruning across commits and crashes.
//!
//! Invariant 1: opening an engine reads only its manifest, and each run loads
//! its footer, filter, index and tombstones on first use and caches them.
//!
//! Witness 1: two flushed runs hold disjoint key ranges with one key per data
//! block, wrapped in a store that counts every `get_opts` call by path. Boot
//! issues one manifest read and zero run reads. Reading a key in the first
//! run fetches its footer, metadata and one block while the second run sees
//! zero reads. Reading the first run's other block issues one block read and
//! no metadata read.
//!
//! Invariant 2: each commit leaves only the newest manifest under `manifests/`,
//! a crash between commit and prune leaves a store that opens at the new
//! manifest, and the next commit prunes every older one. Two writers racing on
//! the same sequence fence the loser.
//!
//! Witness 2: clean flushes leave one manifest, a `CrashStore` armed for two
//! writes fails the prune after creating manifest 3 while leaving 2 and 3 on
//! disk, reopening recovers manifest 3 and its writes, the next clean flush
//! prunes both 2 and 3, and a stale engine fails with `Error::Fenced`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use basisdb_mvcc::{Conflict, Events, Op, Txn, Value};
use basisdb_storage::{Engine, EngineOptions, Error, Span};
use common::crash::CrashStore;
use futures_util::TryStreamExt;
use futures_util::stream::BoxStream;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
};

#[derive(Debug)]
struct SpyStore {
    inner: Arc<dyn ObjectStore>,
    gets: Mutex<HashMap<String, usize>>,
}

impl SpyStore {
    fn new(inner: Arc<dyn ObjectStore>) -> SpyStore {
        SpyStore { inner, gets: Mutex::new(HashMap::new()) }
    }

    fn count(&self, location: &str) -> usize {
        *self.gets.lock().unwrap().get(location).unwrap_or(&0)
    }

    fn count_prefix(&self, prefix: &str) -> usize {
        self.gets
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.starts_with(prefix))
            .map(|(_, count)| *count)
            .sum()
    }
}

impl fmt::Display for SpyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SpyStore({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for SpyStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        *self.gets.lock().unwrap().entry(location.to_string()).or_insert(0) += 1;
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

fn put(pairs: &[(&[u8], &[u8])]) -> Txn {
    let success = pairs
        .iter()
        .map(|(k, v)| Op::Put { key: k.to_vec(), value: Value::Bytes(v.to_vec()) })
        .collect();
    Txn { success, ..Txn::default() }
}

async fn list_manifests(store: &dyn ObjectStore, root: &Path) -> Vec<u64> {
    let prefix = root.clone().join("manifests");
    let listed: Vec<ObjectMeta> = store.list(Some(&prefix)).try_collect().await.unwrap();
    let mut sequences: Vec<u64> = listed
        .into_iter()
        .filter_map(|meta| meta.location.filename()?.parse::<u64>().ok())
        .collect();
    sequences.sort_unstable();
    sequences
}

#[tokio::test]
async fn load_runs_lazily_on_first_read() {
    let backing = Arc::new(InMemory::new());
    let root = Path::from("replica");
    let options = EngineOptions { block_bytes: 30, cache_bytes: 4096 };

    let mut writer = Engine::open(backing.clone(), root.clone(), options.clone()).await.unwrap();
    writer
        .apply(1, put(&[(b"a0", b"v0"), (b"a1", b"v1"), (b"a2", b"v2")]), Events::Skip)
        .await
        .unwrap();
    writer.flush(1).await.unwrap();
    writer
        .apply(2, put(&[(b"z0", b"v3"), (b"z1", b"v4"), (b"z2", b"v5")]), Events::Skip)
        .await
        .unwrap();
    writer.flush(2).await.unwrap();
    let run_z = format!("replica/{}", writer.manifest().runs[0].location);
    let run_a = format!("replica/{}", writer.manifest().runs[1].location);
    drop(writer);

    let spy = Arc::new(SpyStore::new(backing));
    let engine = Engine::open(spy.clone(), root, options).await.unwrap();
    assert_eq!(spy.count_prefix("replica/manifests/"), 1, "boot reads only the manifest");
    assert_eq!(spy.count_prefix("replica/runs/"), 0, "boot reads no run files");

    let reader = engine.reader();
    let found = reader.get(b"a0", 2).await.unwrap().expect("a0 exists");
    assert_eq!(found.record.value, Value::Bytes(b"v0".to_vec()));
    assert_eq!(spy.count(&run_a), 3, "first read loads footer, metadata and one data block");
    assert_eq!(spy.count(&run_z), 0, "untouched run stays unloaded");

    let found = reader.get(b"a2", 2).await.unwrap().expect("a2 exists");
    assert_eq!(found.record.value, Value::Bytes(b"v2".to_vec()));
    assert_eq!(spy.count(&run_a), 4, "second block read reuses cached metadata");
    assert_eq!(spy.count(&run_z), 0, "untouched run still stays unloaded");

    let found = reader.get(b"a0", 2).await.unwrap().expect("a0 cached");
    assert_eq!(found.record.value, Value::Bytes(b"v0".to_vec()));
    assert_eq!(spy.count(&run_a), 4, "cached block and metadata issue no object reads");

    let found = reader.get(b"z0", 2).await.unwrap().expect("z0 exists");
    assert_eq!(found.record.value, Value::Bytes(b"v3".to_vec()));
    assert_eq!(spy.count(&run_z), 3, "second run loads metadata on its first read");

    let found = reader.get(b"z2", 2).await.unwrap().expect("z2 exists");
    assert_eq!(found.record.value, Value::Bytes(b"v5".to_vec()));
    assert_eq!(spy.count(&run_z), 4, "second run reuses cached metadata");
}

/// A blind range tombstone and reclamation of a covered run read no data blocks.
#[tokio::test]
async fn reclaim_expired_run_without_reading_its_data() {
    let backing = Arc::new(InMemory::new());
    let root = Path::from("replica");
    let options = EngineOptions { block_bytes: 30, cache_bytes: 4096 };
    let mut engine = Engine::open(backing.clone(), root.clone(), options.clone()).await.unwrap();
    engine
        .apply(1, put(&[(b"log/01", b"first"), (b"log/02", b"second")]), Events::Skip)
        .await
        .unwrap();
    engine.flush(1).await.unwrap();
    let expired = format!("replica/{}", engine.manifest().runs[0].location);
    drop(engine);

    let spy = Arc::new(SpyStore::new(backing));
    let mut engine = Engine::open(spy.clone(), root, options).await.unwrap();
    let span = Span { start: b"log/".to_vec(), end: Some(b"log/03".to_vec()) };
    engine.apply_range_tombstone(2, span.clone()).unwrap();
    assert_eq!(spy.count_prefix("replica/runs/"), 0, "apply needs no run reads");
    engine.compact(2).unwrap();
    engine.flush(2).await.unwrap();
    engine.compact_runs(0..2).await.unwrap();
    assert_eq!(spy.count(&expired), 2, "only the footer and metadata were read");
    assert!(engine.manifest().runs.is_empty(), "both the expired run and its tombstone are gone");
    assert!(spy.list(Some(&Path::from("replica/runs"))).try_next().await.unwrap().is_none());
    let result = engine.reader().scan(&span, 2, 10).await.unwrap();
    assert_eq!(result.kvs, Vec::new());
}

/// Retention preserves the cutoff key, younger keys and later writes to the expired span.
#[tokio::test]
async fn reclaim_expired_part_of_run_and_replay_delete_events() {
    let backing = Arc::new(InMemory::new());
    let root = Path::from("replica");
    let options = EngineOptions::default();
    let open = || Engine::open(backing.clone(), root.clone(), options.clone());
    let mut engine = open().await.unwrap();
    engine
        .apply(
            1,
            put(&[(b"log/01", b"expired"), (b"log/02", b"cutoff"), (b"log/03", b"younger")]),
            Events::Skip,
        )
        .await
        .unwrap();
    engine.flush(1).await.unwrap();
    let expired = Span { start: b"log/".to_vec(), end: Some(b"log/02".to_vec()) };
    engine.apply_range_tombstone(2, expired.clone()).unwrap();
    assert!(matches!(
        engine.apply_range_tombstone(2, Span::all()),
        Err(Error::Conflict(Conflict::VersionNotIncreasing { version: 2, last: 2 }))
    ));
    engine.apply_range_tombstone(3, expired).unwrap();
    engine.flush(3).await.unwrap();
    drop(engine);

    let mut engine = open().await.unwrap();
    assert!(engine.reader().get(b"log/01", 1).await.unwrap().is_some());
    assert!(engine.reader().get(b"log/01", 3).await.unwrap().is_none());
    let events = engine.reader().events(&Span::all(), 2..=3).await.unwrap();
    assert_eq!(events.len(), 1, "repeating retention does not emit another delete");
    assert_eq!(events[0].key, b"log/01");
    assert_eq!(events[0].revision, 2);
    assert!(events[0].record.is_none());

    engine.apply(4, put(&[(b"log/01", b"backfill")]), Events::Skip).await.unwrap();
    engine.flush(4).await.unwrap();
    engine.compact(3).unwrap();
    engine.compact_runs(0..3).await.unwrap();
    let keys: Vec<_> = engine
        .reader()
        .scan(&Span::all(), 3, 10)
        .await
        .unwrap()
        .kvs
        .into_iter()
        .map(|kv| kv.key)
        .collect();
    assert_eq!(keys, [b"log/02".to_vec(), b"log/03".to_vec()]);
    let value = open().await.unwrap().reader().get(b"log/01", 4).await.unwrap().unwrap();
    assert_eq!(value.record.value, Value::Bytes(b"backfill".to_vec()));
}

/// Reclaiming a month of daily runs to one week frees their stored bytes.
#[tokio::test]
async fn reduce_a_month_of_runs_to_one_week_on_disk() {
    const DAYS: u64 = 30;
    const KEEP: u64 = 7;
    const ROWS: u64 = 32;
    const DAY_MS: u64 = 24 * 60 * 60 * 1000;

    let directory = tempfile::tempdir().unwrap();
    let backing = object_store::local::LocalFileSystem::new_with_prefix(directory.path())
        .unwrap()
        .with_fsync(true);
    let spy = Arc::new(SpyStore::new(Arc::new(backing)));
    let root = Path::from("replica");
    let options = EngineOptions::default();
    let open = || Engine::open(spy.clone(), root.clone(), options.clone());
    let key = |timestamp: u64| [b"log/".as_slice(), &timestamp.to_be_bytes()].concat();
    let mut engine = open().await.unwrap();
    for day in 0..DAYS {
        let success = (0..ROWS)
            .map(|row| Op::Put {
                key: key(day * DAY_MS + row),
                value: Value::Bytes(vec![42; 4096]),
            })
            .collect();
        engine.apply(day + 1, Txn { success, ..Txn::default() }, Events::Skip).await.unwrap();
        engine.flush(day + 1).await.unwrap();
    }
    let cutoff = key((DAYS - KEEP) * DAY_MS);
    let before: u64 = engine.manifest().runs.iter().map(|file| file.bytes).sum();
    let expired: Vec<_> = engine
        .manifest()
        .runs
        .iter()
        .filter(|file| file.keys.end.as_ref().is_some_and(|end| end <= &cutoff))
        .map(|file| format!("replica/{}", file.location))
        .collect();
    assert_eq!(expired.len() as u64, DAYS - KEEP);
    drop(engine);

    let revision = DAYS + 1;
    let mut engine = open().await.unwrap();
    let span = Span { start: b"log/".to_vec(), end: Some(cutoff.clone()) };
    engine.apply_range_tombstone(revision, span.clone()).unwrap();
    assert_eq!(spy.count_prefix("replica/runs/"), 0);
    engine.compact(revision).unwrap();
    engine.flush(revision).await.unwrap();
    engine.reclaim_covered_runs().await.unwrap();
    engine.sweep().await.unwrap();
    for location in expired {
        assert_eq!(spy.count(&location), 2, "{location} only had its metadata read");
    }
    assert!(engine.prepare_retention_compaction().await.unwrap().is_none());
    for file in engine.manifest().runs.iter().filter(|file| file.entries > 0) {
        assert_eq!(spy.count(&format!("replica/{}", file.location)), 2);
    }
    let remaining: Vec<_> = spy.list(Some(&root.clone().join("runs"))).try_collect().await.unwrap();
    let after: u64 = remaining.iter().map(|file| file.size).sum();
    assert!(after * 4 <= before, "month bytes {before}, retained bytes {after}");
    drop(engine);

    let engine = open().await.unwrap();
    let expired = engine.reader().scan(&span, revision, 1).await.unwrap();
    assert_eq!(expired.kvs, Vec::new());
    let retained = engine.reader().scan(&Span::all(), revision, usize::MAX).await.unwrap();
    let original = Value::Bytes(vec![42; 4096]);
    assert!(retained.kvs.iter().all(|entry| entry.record.value == original));
    let keys: Vec<_> = retained.kvs.into_iter().map(|entry| entry.key).collect();
    let expected: Vec<_> = (DAYS - KEEP..DAYS)
        .flat_map(|day| (0..ROWS).map(move |row| key(day * DAY_MS + row)))
        .collect();
    assert_eq!(keys, expected);
}

#[tokio::test]
async fn prune_older_manifests_across_crash() {
    let backing: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let objects = Arc::new(CrashStore::new(backing.clone()));
    let root = Path::from("replica");
    let options = EngineOptions { block_bytes: 64, cache_bytes: 4096 };

    let mut engine = Engine::open(objects.clone(), root.clone(), options.clone()).await.unwrap();
    engine.apply(1, put(&[(b"k1", b"v1")]), Events::Skip).await.unwrap();
    engine.flush(1).await.unwrap();
    assert_eq!(list_manifests(&*backing, &root).await, vec![1]);

    engine.apply(2, put(&[(b"k2", b"v2")]), Events::Skip).await.unwrap();
    engine.flush(2).await.unwrap();
    assert_eq!(list_manifests(&*backing, &root).await, vec![2]);

    // Write 1 finishes the run upload and write 2 creates manifest 3, so the
    // prune delete fails as a crash between commit and prune.
    engine.apply(3, put(&[(b"k3", b"v3")]), Events::Skip).await.unwrap();
    objects.arm(2);
    assert!(engine.flush(3).await.is_err(), "crash aborts the prune delete");
    assert_eq!(engine.manifest().applied, 3, "publish before pruning");
    assert_eq!(list_manifests(&*backing, &root).await, vec![2, 3]);

    objects.disarm();
    let mut reopened = Engine::open(objects.clone(), root.clone(), options.clone()).await.unwrap();
    assert_eq!(reopened.manifest().sequence, 3);
    assert_eq!(reopened.manifest().applied, 3);
    let found = reopened.reader().get(b"k3", 3).await.unwrap().expect("k3 survives");
    assert_eq!(found.record.value, Value::Bytes(b"v3".to_vec()));

    // The next commit deletes every older manifest, including the one left behind.
    reopened.apply(4, put(&[(b"k4", b"v4")]), Events::Skip).await.unwrap();
    reopened.flush(4).await.unwrap();
    assert_eq!(list_manifests(&*backing, &root).await, vec![4]);

    // A second writer racing on the same sequence is fenced.
    let mut stale = Engine::open(objects.clone(), root.clone(), options).await.unwrap();
    reopened.apply(5, put(&[(b"k5", b"v5")]), Events::Skip).await.unwrap();
    reopened.flush(5).await.unwrap();
    stale.apply(5, put(&[(b"k5", b"other")]), Events::Skip).await.unwrap();
    assert!(matches!(stale.flush(5).await, Err(Error::Fenced { sequence: 5 })));
    assert!(matches!(stale.sweep().await, Err(Error::CommitUncertain)));

    objects.arm(2);
    assert!(reopened.compact_runs(0..2).await.is_err(), "compaction prune fails");
    assert_eq!(reopened.manifest().sequence, 6, "the committed run is published");
    objects.disarm();
    reopened.sweep().await.unwrap();
    let restored = Engine::open(objects, root, EngineOptions::default()).await.unwrap();
    assert_eq!(
        restored.reader().get(b"k5", 5).await.unwrap().unwrap().record.value,
        Value::Bytes(b"v5".to_vec())
    );
}

#[tokio::test]
async fn install_frozen_flush_preserves_newer_applies() {
    let backing = Arc::new(InMemory::new());
    let root = Path::from("replica");
    let options = EngineOptions::default();
    let mut engine = Engine::open(backing.clone(), root.clone(), options.clone()).await.unwrap();
    engine.apply(1, put(&[(b"k", b"sealed")]), Events::Skip).await.unwrap();
    engine.apply(2, put(&[(b"k", b"tail")]), Events::Skip).await.unwrap();
    let pinned = engine.reader().pin(2).unwrap();
    let frozen = engine.freeze_flush(1).unwrap();
    assert_eq!(engine.memtable_bytes(), 0, "new writes use a fresh memtable");
    engine.apply(3, put(&[(b"k", b"active")]), Events::Skip).await.unwrap();
    for (at, value) in [(1, &b"sealed"[..]), (2, b"tail"), (3, b"active")] {
        let found = engine.reader().get(b"k", at).await.unwrap().unwrap();
        assert_eq!(found.record.value, Value::Bytes(value.to_vec()));
    }
    let written = frozen.write().await.unwrap();
    engine.sweep().await.unwrap();

    let before = Engine::open(backing.clone(), root.clone(), options.clone()).await.unwrap();
    assert_eq!(before.manifest().applied, 0, "writing a run does not commit it");
    engine.install_flush(written).await.unwrap();
    for (at, value) in [(1, &b"sealed"[..]), (2, b"tail"), (3, b"active")] {
        let found = engine.reader().get(b"k", at).await.unwrap().unwrap();
        assert_eq!(found.record.value, Value::Bytes(value.to_vec()));
    }
    assert_eq!(
        pinned.get(b"k").await.unwrap().unwrap().record.value,
        Value::Bytes(b"tail".to_vec())
    );
    let mut after = Engine::open(backing, root, options).await.unwrap();
    assert_eq!(after.manifest().applied, 1);
    assert_eq!(
        after.reader().get(b"k", 1).await.unwrap().unwrap().record.value,
        Value::Bytes(b"sealed".to_vec())
    );
    after.apply(2, put(&[(b"k", b"tail")]), Events::Skip).await.unwrap();
    after.apply(3, put(&[(b"k", b"active")]), Events::Skip).await.unwrap();
    assert_eq!(
        after.reader().get(b"k", 3).await.unwrap(),
        engine.reader().get(b"k", 3).await.unwrap()
    );
}

#[tokio::test]
async fn retry_failed_flush_without_losing_its_memtable() {
    let backing = Arc::new(InMemory::new());
    let objects = Arc::new(CrashStore::new(backing));
    let root = Path::from("replica");
    let mut engine = Engine::open(objects.clone(), root, EngineOptions::default()).await.unwrap();
    engine.apply(1, put(&[(b"k", b"sealed")]), Events::Skip).await.unwrap();
    objects.arm(0);
    assert!(engine.freeze_flush(1).unwrap().write().await.is_err());
    engine.apply(2, put(&[(b"k", b"active")]), Events::Skip).await.unwrap();
    assert!(matches!(engine.freeze_flush(2), Err(Error::FlushPending { through: 1 })));
    objects.disarm();
    engine.flush(1).await.unwrap();
    engine.flush(2).await.unwrap();
    assert_eq!(engine.manifest().applied, 2);
    let found = engine.reader().get(b"k", 1).await.unwrap().unwrap();
    assert_eq!(found.record.value, Value::Bytes(b"sealed".to_vec()));
}

#[tokio::test]
async fn commit_checkpoint_with_its_run() {
    let dir = tempfile::tempdir().unwrap();
    let backing =
        object_store::local::LocalFileSystem::new_with_prefix(dir.path()).unwrap().with_fsync(true);
    let objects = Arc::new(CrashStore::new(Arc::new(backing)));
    let root = Path::from("replica");
    let open = || Engine::open(objects.clone(), root.clone(), EngineOptions::default());
    let mut engine = open().await.unwrap();
    engine.apply(1, put(&[(b"k", b"one")]), Events::Skip).await.unwrap();
    let first = engine.freeze_checkpoint(1, b"one".to_vec()).unwrap().write().await.unwrap();
    engine.install_flush(first).await.unwrap();
    assert!(matches!(engine.flush(1).await, Err(Error::CheckpointRequired)));

    // Until the create, reopen sees checkpoint 1. If only pruning fails, it sees checkpoint 2.
    for (writes, expected_revision, expected) in [(0, 1, b"one"), (1, 2, b"two")] {
        engine.apply(2, put(&[(b"k", b"two")]), Events::Skip).await.unwrap();
        assert!(matches!(
            engine.freeze_checkpoint(1, b"one".to_vec()),
            Err(Error::CheckpointOutOfDate { .. })
        ));
        let second = engine.freeze_checkpoint(2, b"two".to_vec()).unwrap().write().await.unwrap();
        objects.arm(writes);
        let error = engine.install_flush(second).await.unwrap_err();
        assert_eq!(matches!(error, Error::PruneFailed { sequence: 2, .. }), writes == 1);
        drop(engine);
        objects.disarm();
        engine = open().await.unwrap();
        assert_eq!(engine.manifest().applied, expected_revision);
        assert_eq!(&*engine.manifest().checkpoint, expected);
        assert_eq!(
            engine.reader().get(b"k", expected_revision).await.unwrap().unwrap().record.value,
            Value::Bytes(expected.to_vec())
        );
    }
    engine.compact_runs(0..1).await.unwrap();
    assert_eq!(&*open().await.unwrap().manifest().checkpoint, b"two");
}

/// A captured snapshot survives compaction and can be restored by digest.
#[tokio::test]
async fn restore_shared_checkpoint_after_source_sweeps() {
    let store = Arc::new(InMemory::new());
    let options = EngineOptions::default();
    let shared = Path::from("shared");
    let follower = Path::from("follower");
    let mut leader = Engine::open(store.clone(), "leader".into(), options.clone()).await.unwrap();
    leader.apply(1, put(&[(b"k", b"first")]), Events::Skip).await.unwrap();
    let written = leader.freeze_checkpoint(1, b"state".to_vec()).unwrap().write().await.unwrap();
    leader.install_flush(written).await.unwrap();
    let snapshot = leader.capture_checkpoint().unwrap();

    leader.apply(2, put(&[(b"k", b"second")]), Events::Skip).await.unwrap();
    let written = leader.freeze_checkpoint(2, b"next".to_vec()).unwrap().write().await.unwrap();
    leader.install_flush(written).await.unwrap();
    leader.compact_runs(0..2).await.unwrap();
    let digest = snapshot.publish(&shared).await.unwrap();
    assert_eq!(snapshot.publish(&shared).await.unwrap(), digest);
    drop(snapshot);
    leader.sweep().await.unwrap();

    let open = || Engine::open(store.clone(), follower.clone(), options.clone());
    let mut replica = open().await.unwrap();
    replica.restore_checkpoint(&shared, digest).await.unwrap();
    assert_eq!(replica.reader().applied(), 1);
    let version = open().await.unwrap();
    assert_eq!(&*version.manifest().checkpoint, b"state");
    assert_eq!(
        version.reader().get(b"k", 1).await.unwrap().unwrap().record.value,
        Value::Bytes(b"first".to_vec())
    );
    replica.apply(2, put(&[(b"k", b"second")]), Events::Skip).await.unwrap();
    assert!(matches!(
        replica.restore_checkpoint(&shared, digest).await,
        Err(Error::StaleCheckpoint)
    ));
}
