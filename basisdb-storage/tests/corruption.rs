//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Invariant: a flipped byte in any object the engine wrote is reported as
//! a corruption error and never served (`spec/14-storage.md`, Caches).
//!
//! Witness: Hegel applies puts and mutations, flushes and compacts, then
//! flips one bit of one byte of a random object, a run file or the
//! manifest. Reopening must fail with a corruption error, or every read
//! must either match the in-memory store or fail with one, and a compaction
//! of every run, which reads each file whole and checks its SHA-256, must
//! fail with one. The workload deletes nothing, so no run is dropped unread.

#![allow(clippy::needless_pass_by_value, clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use basisdb_mvcc::{Events, Mutation, Op, Store, Txn, Value};
use basisdb_storage::{Engine, EngineOptions, Error};
use futures_util::TryStreamExt;
use hegel::TestCase;
use hegel::generators as gs;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};

fn options() -> EngineOptions {
    EngineOptions { block_bytes: 64, cache_bytes: 4096 }
}

fn op(tc: &TestCase) -> Op {
    let key = common::draw::key(tc);
    if tc.draw(gs::booleans()) {
        let value = Value::Bytes(vec![u8::try_from(common::draw::index(tc, 9)).unwrap(); 3]);
        return Op::Put { key, value };
    }
    Op::Atomic { key, mutation: Mutation::Add, param: vec![1, 0] }
}

async fn flip(objects: &InMemory, tc: &TestCase) -> Path {
    let listed: Vec<_> = objects.list(None).try_collect().await.unwrap();
    let victim = &listed[common::draw::index(tc, listed.len() - 1)];
    let mut bytes = objects.get(&victim.location).await.unwrap().bytes().await.unwrap().to_vec();
    let at = common::draw::index(tc, bytes.len() - 1);
    bytes[at] ^= 1 << common::draw::index(tc, 7);
    objects.put(&victim.location, PutPayload::from(bytes)).await.unwrap();
    victim.location.clone()
}

fn corrupt(error: &Error) -> bool {
    matches!(error, Error::Corrupt { .. })
}

#[hegel::test]
fn a_flipped_byte_is_reported_never_served(tc: TestCase) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let objects = Arc::new(InMemory::new());
        let root = Path::from("replica");
        let mut engine = Engine::open(objects.clone(), root.clone(), options()).await.unwrap();
        let reference = Store::new();
        let writes = 1 + common::draw::index(&tc, 30);
        for version in 1..=writes as u64 {
            let txn = Txn { success: vec![op(&tc)], ..Txn::default() };
            assert_eq!(
                engine.apply(version, txn.clone(), Events::Collect).await.ok(),
                reference.apply(version, txn, Events::Collect).ok()
            );
            if common::draw::index(&tc, 4) == 0 {
                engine.flush(version).await.unwrap();
            }
        }
        engine.flush(writes as u64).await.unwrap();
        drop(engine);
        let victim = flip(&objects, &tc).await;
        let mut engine = match Engine::open(objects.clone(), root, options()).await {
            Ok(engine) => engine,
            Err(error) => {
                return assert!(corrupt(&error), "reopening after flipping {victim}: {error}");
            }
        };
        for key in common::draw::KEYS {
            match engine.reader().get(key, writes as u64).await {
                Ok(found) => {
                    assert_eq!(found, reference.get(key, writes as u64).unwrap(), "{key:?}");
                }
                Err(error) => {
                    assert!(corrupt(&error), "get {key:?} after flipping {victim}: {error}");
                }
            }
        }
        let runs = engine.manifest().runs.len();
        let compacted = engine.compact_runs(0..runs).await;
        assert!(
            compacted.as_ref().is_err_and(corrupt),
            "compacting after flipping {victim}: {compacted:?}"
        );
    });
}
