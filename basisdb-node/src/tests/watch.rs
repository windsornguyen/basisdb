//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Watchers that fall behind the applier's feed catch up from the store.

use anyhow::{Context, Result};
use basisdb_proto::generated::basisdb::kv::v1::{CompactRequest, TxnRequest, WatchRequest};
use connectrpc::ErrorCode;
use futures_util::{StreamExt, TryStreamExt, stream};

use super::cluster::Cluster;
use super::streams::{records, take};
use super::versioned::{ALL, append_all, put, txn};
use super::{WAIT_LIMIT, wait_for_cluster_leader, wait_on_runtime};
use crate::config::StoreConfig;

/// More writes than the feed holds for a watcher that does not read.
const BURST: usize = 4200;
const IN_FLIGHT: usize = 64;

fn quiet() -> WatchRequest {
    WatchRequest { key: b"a/".to_vec(), range_end: b"a0".to_vec(), ..Default::default() }
}

async fn write(cluster: &Cluster, key: String) -> Result<u64> {
    let request = TxnRequest { success: vec![put(key.as_bytes(), b"v")], ..Default::default() };
    Ok(txn(cluster, &ALL, request).await?.revision)
}

/// Commit `BURST` writes outside the quiet range, a few at a time.
async fn burst(cluster: &Cluster, round: usize) -> Result<()> {
    stream::iter(0..BURST)
        .map(|n| write(cluster, format!("b/{round}/{n:05}")))
        .buffer_unordered(IN_FLIGHT)
        .try_collect::<Vec<_>>()
        .await?;
    Ok(())
}

/// The invariant: a watch on a quiet range is never ended by writes to other
/// ranges, and misses or repeats none of its own range's events. The witness
/// is a watch that is not read while three bursts of `BURST` writes to
/// another range commit, each followed by a write to its range, so the feed
/// drops what it held for the watch three times over. Reading it afterwards
/// must deliver the three quiet writes once each, in revision order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_a_lagging_watch_catches_up_from_history() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 1 << 20).await?;
    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let mut watch = cluster.apis[leader].watch_from(quiet()).await?;
    let mut written = Vec::new();
    for round in 0..3 {
        burst(&cluster, round).await?;
        written.push(write(&cluster, format!("a/{round}")).await?);
    }
    assert_eq!(written, take(&mut watch, written.len()).await?, "the watch lost its range");
    Ok(())
}

/// The invariant: compaction past the next revision a lagging watch needs
/// ends it with `OUT_OF_RANGE` naming the watermark, because history it has not
/// received is gone. The witness is a watch that receives one quiet write,
/// then falls behind a burst and a second quiet write, and the history is
/// compacted at that second write before the watch is read again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_compaction_ends_a_lagging_watch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 1 << 20).await?;
    let watched = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let mut watch = cluster.apis[watched].watch_from(quiet()).await?;
    let first = write(&cluster, "a/0".to_owned()).await?;
    assert_eq!(vec![first], take(&mut watch, 1).await?);

    burst(&cluster, 0).await?;
    let second = write(&cluster, "a/1".to_owned()).await?;
    // A new leader may take over during the burst, so read_index brings its store through `second`.
    let cluster_ref = &cluster;
    cluster
        .group(&ALL)
        .call(|node| async move {
            cluster_ref.runtimes[node].read_index().await?;
            cluster_ref.apis[node]
                .compact_below(CompactRequest { revision: second, ..Default::default() })
                .await
        })
        .await??;
    // Wait until the watched node applies the compaction before polling the stream.
    wait_on_runtime(
        &cluster.runtimes[watched],
        "watched node never applied compaction past the lagging watch",
        || async {
            Ok((cluster.states[watched].read().await.store.watermark() >= second).then_some(()))
        },
    )
    .await?;
    let ended = tokio::time::timeout(WAIT_LIMIT, watch.next())
        .await
        .context("lagging watch never reported compaction")?
        .expect("the watch ends with an error");
    let error = ended.expect_err("the watch is refused past the watermark");
    assert_eq!(ErrorCode::OutOfRange, error.code, "{error:?}");
    let watermark = format!("the compaction watermark is {second}");
    assert!(error.message.as_deref().is_some_and(|m| m.ends_with(&watermark)), "{error:?}");
    Ok(())
}

/// The invariant: a node that replaces its state from a snapshot keeps its
/// watches, which read what the snapshot brought from its store. The witness
/// is a watch on a node held back while the others append forty records and
/// compact their logs every eight entries, so only a snapshot can bring it
/// level. The watch must deliver all forty appends once each, in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_a_watch_follows_a_snapshot_install() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut cluster = Cluster::start_with(dir.path(), 8, StoreConfig::default(), &[2]).await?;
    let mut watch = cluster.apis[2].watch_from(records(1)).await?;
    let appended = append_all(&cluster, &[0, 1], 1..=40, 0).await?;
    cluster.launch(2)?;
    assert_eq!(appended, take(&mut watch, appended.len()).await?, "the watch lost an append");
    Ok(())
}
