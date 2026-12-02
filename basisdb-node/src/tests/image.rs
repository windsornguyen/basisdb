//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Snapshots written while later entries apply.

use std::ops::Bound;

use anyhow::{Result, bail};
use basisdb_proto::generated::basisdb::kv::v1::TxnRequest;

use super::cluster::Cluster;
use super::versioned::{ALL, put, txn};
use super::wait_for_cluster_leader;
use crate::range::RangeId;

/// Entries between snapshots, so many are written while writers run.
const SNAPSHOT_ENTRIES: u64 = 64;
const WRITERS: u64 = 16;
const KEYS_PER_WRITER: u64 = 50;

/// The invariant: a snapshot holds exactly the state at its index, though
/// later entries apply while it is written. The witness is 16 writers putting
/// 50 keys each into a cluster that snapshots every 64 entries: the leader's
/// latest snapshot holds no version past its index, and reads, at its own
/// applied version, the same keys, values and revisions as the live store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_snapshot_holds_the_state_at_its_index() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), SNAPSHOT_ENTRIES).await?;
    let writers = (0..WRITERS).map(|writer| {
        let cluster = &cluster;
        async move {
            for n in 0..KEYS_PER_WRITER {
                let key = format!("a/{writer:02}/{n:02}");
                let request = TxnRequest {
                    success: vec![put(key.as_bytes(), &n.to_le_bytes())],
                    ..Default::default()
                };
                txn(cluster, &ALL, request).await?;
            }
            anyhow::Ok(())
        }
    });
    futures_util::future::try_join_all(writers).await?;
    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let Some((_, held)) =
        crate::snapshot::read(&cluster.configs[leader].for_range(RangeId(1)).snapshot_dir(), None)?
    else {
        bail!("the leader wrote no snapshot");
    };
    let at = held.store.applied();
    assert!(at <= held.applied, "the store at {at} is past the state's index {}", held.applied);
    let everything: (Bound<Vec<u8>>, Bound<Vec<u8>>) = (Bound::Unbounded, Bound::Unbounded);
    let snapshot = held.store.pin(at)?.scan(&everything, usize::MAX);
    let live = cluster.states[leader].read().await.store.pin(at)?.scan(&everything, usize::MAX);
    assert!(!snapshot.kvs.is_empty(), "the snapshot at version {at} holds no key");
    assert_eq!(live, snapshot, "the snapshot at version {at} differs from the store");
    Ok(())
}
