//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A member that missed a node's arrival at a new address, then hears from
//! it as the leader before it has applied that address.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use dedalus_raft::ConfigChange;

use super::group::Group;
use super::incarnation::{Running, Sockets, copy_dir};
use super::{WAIT_LIMIT, test_config, wait_for_cluster_leader, wait_on_runtime};
use crate::command::KvCommand;
use crate::config::NodeConfig;
use crate::incarnation::{MemberId, Slot};
use crate::runtime::RaftRuntime;

const VOTERS: u32 = 3;
/// The slot that joins at an address only the replicated log names.
const JOINING: usize = 3;
/// The voter that is down while it joins.
const MISSED: usize = 2;

/// A voter that was down while node 3 joined at a new address, became a voter
/// and took leadership, restarts knowing only its configured peers. Its first
/// word from node 3 is node 3's own messages, so it must route its replies by
/// the address they advertise. Invariant: the restarted voter follows the
/// leader and applies through the leader's applied index. Witness: its mode
/// and applied index, against the leader's applied index taken once node 3 leads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_member_follows_a_leader_whose_address_it_never_applied() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let sockets = (0..=JOINING).map(|_| Sockets::bind()).collect::<Result<Vec<_>>>()?;
    let configs = configs(dir.path(), &sockets)?;
    let mut nodes = Vec::new();
    for (config, sockets) in configs.iter().zip(&sockets) {
        nodes.push(Some(Running::boot(config.clone(), sockets).await?));
    }
    wait_for_cluster_leader(&runtimes(&nodes), &[0, 1, 2]).await?;

    // The machine comes back with the disk it shut down with. A copy stands
    // in for it, since a stopped node's peer connections outlive it in one
    // process and keep its files open. From here, index 2 of `runtimes` is
    // the joining node.
    let missed = nodes[MISSED].take().context("the missed voter is not running")?;
    missed.shutdown().await?;
    let mut rebooted = configs[MISSED].clone();
    let disk = PathBuf::from(format!("{}-rebooted", rebooted.storage.data_dir.as_str()));
    copy_dir(&PathBuf::from(rebooted.storage.data_dir.as_str()), &disk)?;
    rebooted.storage.data_dir = disk.to_string_lossy().into_owned().into();
    let runtimes = runtimes(&nodes);
    let survivors = Group::new(&runtimes, &[0, 1]);
    let joining = MemberId::first(Slot(u32::try_from(JOINING)?));
    let (raft_addr, client_addr) = sockets[JOINING].addrs()?;
    let route =
        KvCommand::SetPeer { slot: joining.slot(), raft_addr, client_addr, member: joining };
    survivors.propose(route).await?;
    for change in [ConfigChange::AddLearner(joining.node()), ConfigChange::AddVoter(joining.node())]
    {
        change_until_committed(&survivors, &change).await?;
    }
    transfer_until_leading(&runtimes, 2, joining.node()).await?;
    let leader_state = &nodes[JOINING].as_ref().context("the joining node is not running")?.state;
    let target = leader_state.read().await.applied;

    let restarted = Running::boot(rebooted, &sockets[MISSED]).await?;
    let caught_up = wait_on_runtime(
        &restarted.runtime,
        "restarted voter never followed the new leader and applied through its index",
        || async {
            let mode = restarted.runtime.mode().await;
            let applied = restarted.state.read().await.applied;
            Ok((mode == "follower" && applied >= target).then_some(()))
        },
    )
    .await;
    if caught_up.is_err() {
        bail!(
            "the restarted voter is {} at applied index {}, the leader applied {target}",
            restarted.runtime.mode().await,
            restarted.state.read().await.applied,
        );
    }
    drop(restarted.stop().await?);
    for node in nodes.into_iter().flatten() {
        drop(node.stop().await?);
    }
    Ok(())
}

/// The runtimes of the running nodes, in slot order.
fn runtimes(nodes: &[Option<Running>]) -> Vec<Arc<RaftRuntime>> {
    nodes.iter().flatten().map(|node| node.runtime.clone()).collect()
}

/// Three voters that know only each other, and a joining node that knows all four.
fn configs(dir: &std::path::Path, sockets: &[Arc<Sockets>]) -> Result<Vec<NodeConfig>> {
    let addrs = sockets.iter().map(|sockets| sockets.addrs()).collect::<Result<Vec<_>>>()?;
    let slots = (0..).map(Slot).zip(addrs.iter().copied());
    let voters = slots.clone().take(VOTERS as usize).collect::<BTreeMap<_, _>>();
    let everyone = slots.collect::<BTreeMap<_, _>>();
    let mut configs = Vec::new();
    for (slot, (raft_addr, client_addr)) in (0..).map(Slot).zip(addrs) {
        let known = if slot.0 < VOTERS { &voters } else { &everyone };
        let mut config = test_config(&dir.join(slot.to_string()));
        config.slot = slot;
        config.raft_addr = raft_addr;
        config.client_addr = client_addr;
        config.peers = known.iter().map(|(slot, (raft, _))| (*slot, *raft)).collect();
        config.client_peers = known.iter().map(|(slot, (_, client))| (*slot, *client)).collect();
        config.consensus = crate::raft_config(slot);
        config.join = slot.0 >= VOTERS;
        configs.push(config);
    }
    Ok(configs)
}

/// Transfer leadership to `target_node` until `target_index` is the cluster's sole leader.
async fn transfer_until_leading(
    runtimes: &[Arc<RaftRuntime>],
    target_index: usize,
    target_node: dedalus_raft::NodeId,
) -> Result<()> {
    let all = [0, 1, 2];
    let deadline = tokio::time::Instant::now() + WAIT_LIMIT;
    loop {
        let leader = wait_for_cluster_leader(runtimes, &all).await?;
        if leader == target_index {
            return Ok(());
        }
        let waiters: Vec<_> = all
            .iter()
            .map(|&node| {
                let mut notified = Box::pin(runtimes[node].notified());
                notified.as_mut().enable();
                notified
            })
            .collect();
        if let Err(error) = runtimes[leader].transfer_leadership(target_node).await {
            tracing::debug!(%error, "leadership transfer refused, retrying");
            if tokio::time::timeout_at(deadline, futures_util::future::select_all(waiters))
                .await
                .is_err()
            {
                bail!("leadership never transferred to {target_node}: {error}");
            }
        } else if tokio::time::Instant::now() >= deadline {
            bail!("leadership never transferred to {target_node}");
        }
    }
}

/// Propose `change` on the leader until it commits. A learner that has not
/// caught up yet is refused as a voter, and the refusal clears once it has.
async fn change_until_committed(group: &Group, change: &ConfigChange) -> Result<()> {
    let (runtimes, nodes) = group.members();
    let deadline = tokio::time::Instant::now() + WAIT_LIMIT;
    loop {
        let waiters: Vec<_> = nodes
            .iter()
            .map(|&node| {
                let mut notified = Box::pin(runtimes[node].notified());
                notified.as_mut().enable();
                notified
            })
            .collect();
        match group.call(|leader| group.runtime(leader).change_membership(change.clone())).await? {
            Ok(_) => return Ok(()),
            Err(error) => {
                tracing::debug!(%error, "membership change refused, retrying");
                if tokio::time::timeout_at(deadline, futures_util::future::select_all(waiters))
                    .await
                    .is_err()
                {
                    bail!("{change:?} never committed: {error}");
                }
            }
        }
    }
}
