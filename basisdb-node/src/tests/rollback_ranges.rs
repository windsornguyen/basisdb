//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Scenario: rollback-mode nodes, as on Dedalus Machines, whose keyspace is
//! cut at `m` into two ranges. One incarnation and one clean-shutdown proof
//! cover both ranges, so a node resumes both as itself or rejoins both as a
//! new member, never one of each.

use std::sync::Arc;

use anyhow::{Result, bail};
use object_store::memory::InMemory;

use super::group::Group;
use super::incarnation::{
    Running, copy_dir, rollback_configs, wait_for_stale_removed, wait_for_voters,
};
use super::wait_for_cluster_leader;
use crate::command::{KvApplyResult, KvCommand};
use crate::config::NodeConfig;
use crate::incarnation::{MemberId, Slot};
use crate::range::RangeId;
use crate::runtime::RaftRuntime;
use crate::v1::KvName;

/// A key below the split, in range 1, and one above it, in range 2.
const NAMESPACES: [&str; 2] = ["apple", "zebra"];

fn split(mut configs: Vec<NodeConfig>) -> Vec<NodeConfig> {
    for config in &mut configs {
        config.split_keys = vec![b"m".to_vec()];
    }
    configs
}

fn runtime(node: &Running, range: u64) -> Result<Arc<RaftRuntime>> {
    match node.ranges.get(RangeId(range)) {
        Some(hosted) => Ok(hosted.runtime.clone()),
        None => bail!("the node hosts no range {range}"),
    }
}

/// Register a session in `range` and write its namespace's key with it.
async fn write(group: &Group, range: usize) -> Result<()> {
    let KvApplyResult::RegisterSession(session) = group.propose(KvCommand::RegisterSession).await?
    else {
        bail!("session proposal returned the wrong result");
    };
    let put = KvCommand::Put {
        client_id: session.client_id,
        sequence: 1,
        namespace: NAMESPACES[range].to_owned(),
        key: "key".to_owned(),
        body: b"ripe".to_vec(),
        if_match: String::new(),
        if_none_match: false,
    };
    group.propose(put).await?;
    Ok(())
}

/// Witness: a node that shut down cleanly boots as incarnation 1 in both
/// ranges and holds the key it wrote to each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_clean_shutdown_resumes_every_range() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (configs, sockets) = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 1)?;
    let config = split(configs).remove(0);
    let node = Running::boot(config.clone(), &sockets[0]).await?;
    for range in 0..2 {
        write(&Group::new(&[runtime(&node, range as u64 + 1)?], &[0]), range).await?;
    }
    node.shutdown().await?;

    let resumed = Running::boot(config, &sockets[0]).await?;
    for (range, namespace) in NAMESPACES.iter().enumerate() {
        let id = range as u64 + 1;
        let runtime = runtime(&resumed, id)?;
        assert_eq!(MemberId::first(Slot(0)), runtime.member(), "range {id}");
        wait_for_cluster_leader(std::slice::from_ref(&runtime), &[0]).await?;
        runtime.read_index().await?;
        let state = resumed.ranges.get(RangeId(id)).map(|hosted| hosted.state.clone());
        let Some(state) = state else { bail!("range {id} is missing") };
        let record = state.read().await.record(&KvName::new(namespace, "key")?)?;
        assert!(record.is_some(), "range {id} lost its key");
    }
    drop(resumed.stop().await?);
    Ok(())
}

/// Witness: a member restored from an earlier copy of its disk boots as
/// incarnation 2 in both ranges, each range's leader swaps it in for its old
/// identity, and the state it retired goes once both ranges have done so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_rolled_back_member_rejoins_every_range() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (configs, sockets) = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 3)?;
    let configs = split(configs);
    let mut nodes = Vec::new();
    for (config, sockets) in configs.iter().zip(&sockets) {
        nodes.push(Some(Running::boot(config.clone(), sockets).await?));
    }
    let all = [0, 1, 2];
    // Each range's runtimes, indexed by node.
    let mut ranges = Vec::new();
    for range in 0..2 {
        let id = range as u64 + 1;
        let runtimes =
            nodes.iter().flatten().map(|node| runtime(node, id)).collect::<Result<Vec<_>>>()?;
        write(&Group::new(&runtimes, &all), range).await?;
        ranges.push(runtimes);
    }

    let victim = (Group::new(&ranges[0], &all).leader().await? + 1) % 3;
    let stopped = nodes[victim].take().ok_or_else(|| anyhow::anyhow!("victim is not running"))?;
    drop(stopped.stop().await?);
    let epoch = dir.path().join("epoch");
    let victim_dir = std::path::PathBuf::from(configs[victim].storage.data_dir.as_str());
    copy_dir(&victim_dir, &epoch)?;
    fs_err::remove_dir_all(&victim_dir)?;
    copy_dir(&epoch, &victim_dir)?;
    let rejoined = Running::boot(configs[victim].clone(), &sockets[victim]).await?;

    let slot = Slot(u32::try_from(victim)?);
    let survivors: Vec<usize> = all.into_iter().filter(|node| *node != victim).collect();
    let mut expected: Vec<_> = (0..3u32).map(|slot| MemberId::first(Slot(slot)).node()).collect();
    expected[victim] = MemberId::new(slot, 2).node();
    for (range, runtimes) in ranges.iter().enumerate() {
        let id = range as u64 + 1;
        assert_eq!(MemberId::new(slot, 2), runtime(&rejoined, id)?.member(), "range {id}");
        let group = Group::new(runtimes, &survivors);
        wait_for_voters(group.runtime(group.leader().await?), &expected).await?;
    }
    wait_for_stale_removed(&victim_dir).await?;
    drop(rejoined.stop().await?);
    for node in nodes.into_iter().flatten() {
        drop(node.stop().await?);
    }
    Ok(())
}
