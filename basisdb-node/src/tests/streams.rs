//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Following a stream through Watch, and history that rides a snapshot.

use anyhow::{Context, Result, bail};
use basisdb_proto::generated::basisdb::kv::v1::{WatchRequest, WatchResponse};
use connectrpc::ServiceStream;
use futures_util::StreamExt;

use super::cluster::Cluster;
use super::versioned::{ALL, append_all, range};
use super::{WAIT_LIMIT, wait_for_cluster_leader, wait_on_runtime};
use crate::config::StoreConfig;

pub(super) fn records(start_revision: u64) -> WatchRequest {
    WatchRequest {
        key: b"s/r/".to_vec(),
        range_end: b"s/r0".to_vec(),
        start_revision,
        ..Default::default()
    }
}

/// The revisions of the next `count` events, in arrival order.
pub(super) async fn take(
    watch: &mut ServiceStream<WatchResponse>,
    count: usize,
) -> Result<Vec<u64>> {
    let mut revisions = Vec::new();
    while revisions.len() < count {
        let next = tokio::time::timeout(WAIT_LIMIT, watch.next()).await.with_context(|| {
            format!("watch delivered only {} of {count} events", revisions.len())
        })?;
        let Some(response) = next else { bail!("the watch ended after {revisions:?}") };
        let response = response?;
        revisions.extend(response.events.iter().map(|event| event.kv.mod_revision));
    }
    Ok(revisions)
}

/// The invariant: a watcher sees every committed append once, in revision
/// order, even when the node it watches dies and it resumes elsewhere from
/// the last revision it received. The witness is a watch on the leader
/// that reads three of five appends before the leader is killed, then a
/// watch on the new leader from the next revision, which must deliver the
/// other two and five more with no gap, and a range at the resume revision
/// holding exactly the appends seen before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_watch_resumes_after_a_leader_dies() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let mut watch = cluster.apis[leader].watch_from(records(0)).await?;
    let mut appended = append_all(&cluster, &[leader], 1..=5, 0).await?;
    let mut seen = take(&mut watch, 3).await?;
    drop(watch);
    cluster.kill(leader);

    let survivors: Vec<usize> = ALL.into_iter().filter(|node| *node != leader).collect();
    let last = seen[seen.len() - 1];
    let replacement = wait_for_cluster_leader(&cluster.runtimes, &survivors).await?;
    let mut resumed = cluster.apis[replacement].watch_from(records(last + 1)).await?;
    let head = appended[appended.len() - 1];
    appended.extend(append_all(&cluster, &survivors, 6..=10, head).await?);
    seen.extend(take(&mut resumed, appended.len() - seen.len()).await?);
    assert_eq!(appended, seen, "the watch skipped, repeated or reordered an append");

    let before = cluster
        .group(&survivors)
        .call(|node| cluster.apis[node].range_at(range(b"s/r/", b"s/r0", last)))
        .await??;
    let ranged: Vec<u64> = before.kvs.iter().map(|kv| kv.mod_revision).collect();
    assert_eq!(&seen[..3], ranged.as_slice(), "the range at the resume revision disagrees");
    Ok(())
}

/// The invariant: a node that catches up from a snapshot holds the
/// history, not only the newest values, so a range at an old revision on
/// it matches the leader's. The witness is a node held back while the
/// others append forty records and compact their logs every eight entries,
/// so only a snapshot can bring it level, read at the fifth append's
/// revision, where the head still names record five.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_snapshot_carries_history_to_a_late_node() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut cluster = Cluster::start_with(dir.path(), 8, StoreConfig::default(), &[2]).await?;
    let appended = append_all(&cluster, &[0, 1], 1..=40, 0).await?;
    let old = appended[4];
    let expected = cluster
        .group(&[0, 1])
        .call(|node| cluster.apis[node].range_at(range(b"s/", b"s0", old)))
        .await??;
    assert_eq!(6, expected.kvs.len(), "the head and five records");

    cluster.launch(2)?;
    let last = appended[appended.len() - 1];
    wait_on_runtime(
        &cluster.runtimes[2],
        "late node never applied through the last append",
        || async { Ok((cluster.states[2].read().await.applied >= last).then_some(())) },
    )
    .await?;
    let late = cluster.apis[2].range_at(range(b"s/", b"s0", old)).await?;
    assert_eq!(expected.kvs, late.kvs, "the late node's history differs from the leader's");
    Ok(())
}
