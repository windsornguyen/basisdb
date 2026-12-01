//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Scenario: three nodes host four ranges, cut at `b`, `c` and `d`, each its
//! own Raft group over the shared peer streams. These tests drive the client
//! API of whichever node leads the range a call routes to, as a client that
//! follows `NotLeader` would.

use anyhow::{Context, Result, bail};
use basisdb_proto::generated::basisdb::kv::v1::{CrossRange, RangeResponse, TxnRequest};
use connectrpc::ErrorCode;

use super::cluster::Cluster;
use super::group::Group;
use super::until;
use super::versioned::{put, range};
use crate::range::RangeId;
use crate::runtime::RaftRuntime;

const SPLITS: [&str; 3] = ["b", "c", "d"];
/// One key in each range, in range order.
const KEYS: [&[u8]; 4] = [b"apple", b"banana", b"cherry", b"durian"];

/// Range `id` on `nodes`, reached through whichever of them leads it.
fn range_group(cluster: &Cluster, id: u64, nodes: &[usize]) -> Result<Group> {
    let mut runtimes = Vec::new();
    for (node, api) in cluster.apis.iter().enumerate() {
        let Some(range) = api.ranges.get(RangeId(id)) else {
            bail!("node {node} does not host range {id}");
        };
        runtimes.push(range.runtime.clone());
    }
    Ok(Group::new(&runtimes, nodes))
}

async fn read(cluster: &Cluster, nodes: &[usize], id: u64, key: &[u8]) -> Result<RangeResponse> {
    let group = range_group(cluster, id, nodes)?;
    Ok(group.call(|node| cluster.apis[node].range_at(range(key, b"", 0))).await??)
}

/// Witness: a transaction commits in each range and reads back only there,
/// and each range's status counts its own key alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_each_range_serves_its_own_keys() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start_split(dir.path(), &SPLITS).await?;
    let all = [0, 1, 2];
    for (index, key) in KEYS.iter().enumerate() {
        let id = index as u64 + 1;
        let request = TxnRequest { success: vec![put(key, b"ripe")], ..Default::default() };
        let committed = range_group(&cluster, id, &all)?
            .call(|node| cluster.apis[node].txn_apply(request.clone()))
            .await??;
        assert!(committed.succeeded);
    }
    for (index, key) in KEYS.iter().enumerate() {
        let found = read(&cluster, &all, index as u64 + 1, key).await?;
        assert_eq!(vec![(key.to_vec(), b"ripe".to_vec())], pairs(&found));
    }
    // Status reads each range's local state, so a range this node follows
    // counts its key once the node has applied the write.
    let leader = range_group(&cluster, 1, &all)?.leader().await?;
    let api = cluster.apis[leader].clone();
    let runtimes: Vec<_> = api.ranges.iter().map(|range| range.runtime.clone()).collect();
    let runtimes: Vec<&RaftRuntime> = runtimes.iter().map(AsRef::as_ref).collect();
    until(&runtimes, || {
        let api = api.clone();
        async move {
            let status = api.range_statuses().await?;
            Ok(status.len() == 4 && status.iter().all(|range| range.key_count == 1))
        }
    })
    .await?;
    let status = api.range_statuses().await?;
    let spans: Vec<(&[u8], &[u8])> =
        status.iter().map(|range| (&range.start_key[..], &range.end_key[..])).collect();
    assert_eq!(vec![(&b""[..], &b"b"[..]), (b"b", b"c"), (b"c", b"d"), (b"d", b"")], spans);
    Ok(())
}

/// Witness: a transaction whose keys lie in two ranges is refused with a
/// `CrossRange` detail naming both, and neither key is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_cross_range_calls_are_refused_whole() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start_split(dir.path(), &SPLITS).await?;
    let all = [0, 1, 2];
    let request = TxnRequest {
        success: vec![put(KEYS[0], b"left"), put(KEYS[2], b"right")],
        ..Default::default()
    };
    let leader = range_group(&cluster, 1, &all)?.leader().await?;
    let Err(refused) = cluster.apis[leader].txn_apply(request).await else {
        bail!("a transaction across ranges 1 and 3 committed");
    };
    assert_eq!(ErrorCode::InvalidArgument, refused.code);
    let detail = refused
        .details
        .iter()
        .find(|detail| detail.type_url.ends_with("basisdb.kv.v1.CrossRange"))
        .and_then(|detail| detail.debug.clone());
    let Some(detail) = detail else { bail!("refusal carries no CrossRange detail: {refused:?}") };
    let detail: CrossRange = serde_json::from_value(detail)?;
    assert_eq!(vec![1, 3], detail.range_ids);
    let spanning = cluster.apis[leader].range_at(range(b"a", b"z", 0)).await;
    assert_eq!(Some(ErrorCode::InvalidArgument), spanning.err().map(|error| error.code));
    assert_eq!(0, read(&cluster, &all, 1, KEYS[0]).await?.kvs.len());
    assert_eq!(0, read(&cluster, &all, 3, KEYS[2]).await?.kvs.len());
    Ok(())
}

/// Witness: moving one range's leadership leaves every other range's leader
/// in place, and after a node dies every range elects again among the
/// survivors and still serves what it committed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_ranges_elect_independently() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start_split(dir.path(), &SPLITS).await?;
    let all = [0, 1, 2];
    for (index, key) in KEYS.iter().enumerate() {
        let request = TxnRequest { success: vec![put(key, b"ripe")], ..Default::default() };
        range_group(&cluster, index as u64 + 1, &all)?
            .call(|node| cluster.apis[node].txn_apply(request.clone()))
            .await??;
    }
    let mut leaders = Vec::new();
    for id in 1..=4 {
        leaders.push(range_group(&cluster, id, &all)?.leader().await?);
    }
    let target = (leaders[1] + 1) % 3;
    let moved = range_group(&cluster, 2, &all)?;
    moved.runtime(leaders[1]).transfer_leadership(moved.runtime(target).member().node()).await?;
    // The transfer replies when the old leader steps down, before statuses may reflect it.
    let runtimes = all.map(|node| moved.runtime(node));
    until(&runtimes, || async {
        Ok(all.iter().all(|&node| (moved.runtime(node).mode() == "leader") == (node == target)))
    })
    .await
    .context("range 2 did not elect the transfer target as its sole leader")?;
    for (index, leader) in leaders.iter().enumerate().filter(|(index, _)| *index != 1) {
        let id = index as u64 + 1;
        assert_eq!(*leader, range_group(&cluster, id, &all)?.leader().await?, "range {id}");
    }

    let victim = leaders[0];
    cluster.kill(victim);
    let survivors: Vec<usize> = all.into_iter().filter(|node| *node != victim).collect();
    for (index, key) in KEYS.iter().enumerate() {
        let found = read(&cluster, &survivors, index as u64 + 1, key).await?;
        assert_eq!(vec![(key.to_vec(), b"ripe".to_vec())], pairs(&found), "range {}", index + 1);
    }
    Ok(())
}

fn pairs(response: &RangeResponse) -> Vec<(Vec<u8>, Vec<u8>)> {
    response.kvs.iter().map(|kv| (kv.key.clone(), kv.value.clone())).collect()
}
