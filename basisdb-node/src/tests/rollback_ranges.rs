//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Scenario: rollback-mode nodes, as on Dedalus Machines, whose keyspace is
//! cut at `m` into two ranges. One incarnation and one clean-shutdown proof
//! cover both ranges, so a node resumes both as itself or rejoins both as a
//! new member, never one of each.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use basisdb_proto::generated::basisdb::admin::v1::RejoinRequest;
use connectrpc::ErrorCode;
use object_store::memory::InMemory;

use super::group::Group;
use super::incarnation::{Running, copy_dir, rollback_configs, wait_for_voters};
use super::meta_range::wait_for_generation;
use super::{until, wait_for_cluster_leader};
use crate::command::{KvApplyResult, KvCommand};
use crate::config::NodeConfig;
use crate::incarnation::{Durability, MemberId, Slot};
use crate::range::RangeId;
use crate::runtime::RaftRuntime;
use crate::token::{AdminToken, ClientAuth};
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
async fn write(group: &Group, range: usize, body: &[u8]) -> Result<()> {
    let KvApplyResult::RegisterSession(session) = group.propose(KvCommand::RegisterSession).await?
    else {
        bail!("session proposal returned the wrong result");
    };
    let put = KvCommand::Put {
        client_id: session.client_id,
        sequence: 1,
        namespace: NAMESPACES[range].to_owned(),
        key: "key".to_owned(),
        body: body.to_vec(),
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
        write(&Group::new(&[runtime(&node, range as u64 + 1)?], &[0]), range, b"ripe").await?;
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
        let record = state.read().await.record(&KvName::new(namespace, "key")?).await?;
        assert!(record.is_some(), "range {id} lost its key");
    }
    drop(resumed.stop().await?);
    Ok(())
}

/// Witness: a member restored from an earlier copy of its disk boots as
/// incarnation 2 in both ranges, and each range's leader swaps it in for
/// its old identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_rolled_back_member_rejoins_every_range() -> Result<()> {
    rolled_back_member_rejoins(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rolled_back_member_catches_up_on_metadata_and_data() -> Result<()> {
    rolled_back_member_rejoins(true).await
}

async fn rolled_back_member_rejoins(with_meta: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (configs, sockets) = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 3)?;
    let configs = split(configs);
    let mut nodes = Vec::new();
    for (config, sockets) in configs.iter().zip(&sockets) {
        nodes.push(Some(Running::boot_ranges(config.clone(), sockets, with_meta).await?));
    }
    let all = [0, 1, 2];
    // Each range's runtimes, indexed by node.
    let mut ranges = Vec::new();
    for range in 0..2 {
        let id = range as u64 + 1;
        let runtimes =
            nodes.iter().flatten().map(|node| runtime(node, id)).collect::<Result<Vec<_>>>()?;
        write(&Group::new(&runtimes, &all), range, b"ripe").await?;
        ranges.push(runtimes);
    }

    let victim = (Group::new(&ranges[0], &all).leader().await? + 1) % 3;
    let stopped = nodes[victim].take().ok_or_else(|| anyhow::anyhow!("victim is not running"))?;
    drop(stopped.stop().await?);
    let epoch = dir.path().join("epoch");
    let victim_dir = std::path::PathBuf::from(configs[victim].storage.data_dir.as_str());
    copy_dir(&victim_dir, &epoch)?;
    let slot = Slot(u32::try_from(victim)?);
    let member = MemberId::new(slot, 2);
    let survivors: Vec<usize> = all.into_iter().filter(|node| *node != victim).collect();
    if with_meta {
        let data_leader = Group::new(&ranges[0], &survivors).leader().await?;
        let (raft_addr, client_addr) = sockets[victim].addrs()?;
        let refused = crate::admin::call_rejoin(
            configs[data_leader].client_addr,
            RejoinRequest {
                slot: u64::from(slot.0),
                member_id: member.node().0,
                raft_addr: raft_addr.to_string(),
                client_addr: client_addr.to_string(),
                range_id: 1,
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, ErrorCode::Unavailable);
        assert_eq!(refused.message.as_deref(), Some("the node must join the metadata range first"));

        let catalogs =
            nodes.iter().flatten().map(|node| runtime(node, 0)).collect::<Result<Vec<_>>>()?;
        let leader = wait_for_cluster_leader(&catalogs, &[0, 1]).await?;
        let catalog = &nodes[survivors[leader]].as_ref().context("missing metadata leader")?.ranges;
        wait_for_generation(catalog, 1).await?;
        assert_eq!(crate::meta::bump_generation(catalog, RangeId(1), 1).await?, 2);
    }
    for (range, runtimes) in ranges.iter().enumerate() {
        write(&Group::new(runtimes, &survivors), range, b"after the epoch").await?;
    }
    fs_err::remove_dir_all(&victim_dir)?;
    copy_dir(&epoch, &victim_dir)?;
    let rejoined =
        Running::boot_ranges(configs[victim].clone(), &sockets[victim], with_meta).await?;

    let mut expected: Vec<_> = (0..3u32).map(|slot| MemberId::first(Slot(slot)).node()).collect();
    expected[victim] = member.node();
    if with_meta {
        let meta = runtime(&rejoined, 0)?;
        assert_eq!(member, meta.member());
        wait_for_voters(&meta, &expected).await?;
        wait_for_generation(&rejoined.ranges, 2).await?;
    }
    for (range, runtimes) in ranges.iter().enumerate() {
        let id = range as u64 + 1;
        let hosted = rejoined.ranges.get(RangeId(id)).context("missing data range")?;
        assert_eq!(member, hosted.runtime.member(), "range {id}");
        let group = Group::new(runtimes, &survivors);
        wait_for_voters(group.runtime(group.leader().await?), &expected).await?;
        let key = KvName::new(NAMESPACES[range], "key")?;
        until(&[&hosted.runtime], || async {
            Ok(hosted
                .state
                .read()
                .await
                .record(&key)
                .await?
                .is_some_and(|record| record.body == b"after the epoch"))
        })
        .await
        .with_context(|| format!("range {id} did not catch up after rollback"))?;
    }
    drop(rejoined.stop().await?);
    for node in nodes.into_iter().flatten() {
        drop(node.stop().await?);
    }
    Ok(())
}

/// The restarted voter never applied the new peer's address. A configured
/// follower must get its admission request to that peer in both groups.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_rejoin_reaches_an_unconfigured_leader() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut configs, sockets) = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 4)?;
    let joining = MemberId::first(Slot(3));
    let token = AdminToken::new("test-admin")?;
    for config in &mut configs {
        config.auth = ClientAuth::Token { client: token.digest(), admin: token.digest() };
        if let Durability::Rollback(rollback) = &mut config.durability {
            rollback.admin_token = Some(token.clone());
        }
    }
    for config in &mut configs[..3] {
        config.peers.remove(&joining.slot());
        config.client_peers.remove(&joining.slot());
    }
    configs[3].join = true;
    let mut nodes = Vec::new();
    for (config, sockets) in configs.iter().zip(&sockets) {
        nodes.push(Running::boot_ranges(config.clone(), sockets, true).await?);
    }
    let missed = nodes.remove(0);
    wait_for_generation(&missed.ranges, 1).await?;
    drop(missed.stop().await?);

    let (raft_addr, client_addr) = sockets[3].addrs()?;
    let mut leaders = Vec::new();
    for id in [0, 1] {
        let runtimes = nodes.iter().map(|node| runtime(node, id)).collect::<Result<Vec<_>>>()?;
        let survivors = Group::new(&runtimes, &[0, 1]);
        let request = RejoinRequest {
            slot: u64::from(joining.slot().0),
            member_id: joining.node().0,
            raft_addr: raft_addr.to_string(),
            client_addr: client_addr.to_string(),
            range_id: id,
            meta_range: id == 0,
            ..Default::default()
        };
        survivors
            .call(|leader| {
                crate::admin::call_rejoin(
                    configs[leader + 1].client_addr,
                    request.clone(),
                    Some(&token),
                    None,
                )
            })
            .await??;
        survivors
            .call(|leader| survivors.runtime(leader).transfer_leadership(joining.node()))
            .await??;
        let leader = runtimes[2].clone();
        until(&[&leader], || async { Ok(leader.progress().is_leader) }).await?;
        leaders.push(leader);
    }
    let catalog = &nodes[2].ranges;
    assert_eq!(crate::meta::bump_generation(catalog, RangeId(1), 1).await?, 2);
    let restarted = Running::boot_ranges(configs[0].clone(), &sockets[0], true).await?;
    let replacement = MemberId::new(Slot(0), 2);
    let expected = [replacement, MemberId::first(Slot(1)), MemberId::first(Slot(2)), joining]
        .map(MemberId::node);
    tokio::time::timeout(Duration::from_secs(12), async {
        for (id, leader) in leaders.iter().enumerate() {
            let local = runtime(&restarted, id as u64)?;
            assert_eq!(local.member(), replacement);
            wait_for_voters(leader, &expected).await?;
            wait_for_voters(&local, &expected).await?;
        }
        wait_for_generation(&restarted.ranges, 2).await
    })
    .await
    .context("the replacement never reached the unconfigured leader")??;
    drop(restarted.stop().await?);
    for node in nodes {
        drop(node.stop().await?);
    }
    Ok(())
}

/// A clean shutdown preserves the local state of a rejoining range. The
/// next boot must still ask the leader to admit the same incarnation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clean_restart_continues_pending_rollback_admission() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut configs, sockets) = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 3)?;
    for config in &mut configs[1..] {
        config.durability = Durability::Stable;
    }
    let mut nodes = Vec::new();
    for (config, sockets) in configs.iter().zip(&sockets) {
        nodes.push(Running::boot_ranges(config.clone(), sockets, true).await?);
    }
    wait_for_generation(&nodes[0].ranges, 1).await?;
    for node in nodes {
        drop(node.stop().await?);
    }

    let waiting = Running::boot_ranges(configs[0].clone(), &sockets[0], true).await?;
    let member = MemberId::new(Slot(0), 2);
    for id in [0, 1] {
        let raft = runtime(&waiting, id)?;
        assert_eq!(raft.member(), member);
        super::incarnation::wait_for_mode(&raft, "quorum lost").await?;
    }
    waiting.shutdown().await?;

    let peers = [
        Running::boot_ranges(configs[1].clone(), &sockets[1], true).await?,
        Running::boot_ranges(configs[2].clone(), &sockets[2], true).await?,
    ];
    let resumed = Running::boot_ranges(configs[0].clone(), &sockets[0], true).await?;
    let voters = [member, MemberId::first(Slot(1)), MemberId::first(Slot(2))].map(MemberId::node);
    let caught_up = tokio::time::timeout(Duration::from_secs(12), async {
        for id in [0, 1] {
            let raft = runtime(&resumed, id)?;
            assert_eq!(raft.member(), member);
            wait_for_voters(&raft, &voters).await?;
            let stale = configs[0].for_range(RangeId(id)).stale_dir(1);
            until(&[&raft], || async { Ok(!stale.exists()) }).await?;
        }
        wait_for_generation(&resumed.ranges, 1).await
    })
    .await;
    drop(resumed.stop().await?);
    for peer in peers {
        drop(peer.stop().await?);
    }
    caught_up.context("clean restart did not resume pending admission")??;
    Ok(())
}
