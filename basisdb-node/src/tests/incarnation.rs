//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Rollback-mode boots against an in-memory incarnation store.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use fs_err as fs;
use object_store::memory::InMemory;
use tokio::net::TcpListener;
use tokio::sync::RwLock;

use super::{
    put_command, registered_session, test_config, wait_for_cluster_leader, wait_for_replicated_key,
    wait_for_runtime_leader,
};
use crate::command::{KvCommand, KvState};
use crate::config::NodeConfig;
use crate::incarnation::{Durability, IncarnationStore, MemberId, Rollback, Slot};
use crate::runtime::RaftRuntime;
use crate::service::{KvApi, kv_app};
use crate::transport::raft_app;
use crate::v1::KvName;

/// A clean shutdown's proof resumes one boot as the same member; a second boot
/// from the same epoch finds the proof consumed and must rejoin as a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_clean_shutdown_resumes_exactly_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 1).await?.remove(0);
    let node = Running::boot(config.clone()).await?;
    wait_for_runtime_leader(&node.runtime).await?;
    let client_id = registered_session(&node.runtime).await?;
    node.runtime.propose(put_command(client_id, 1, false)).await?;
    let runtime = node.stop().await;
    runtime.shutdown().await?;
    drop(runtime);
    let epoch = dir.path().join("epoch");
    copy_dir(&data_dir(&config), &epoch)?;

    let resumed = Running::boot(config.clone()).await?;
    assert_eq!(MemberId::first(Slot(0)), resumed.runtime.member());
    wait_for_runtime_leader(&resumed.runtime).await?;
    resumed.runtime.read_index().await?;
    assert!(resumed.state.read().await.record(&KvName::new("test", "key")?)?.is_some());
    drop(resumed.stop().await);

    fs::remove_dir_all(data_dir(&config))?;
    copy_dir(&epoch, &data_dir(&config))?;
    let rebooted = Running::boot(config.clone()).await?;
    assert_eq!(MemberId::new(Slot(0), 2), rebooted.runtime.member());
    assert!(data_dir(&config).join("stale-1/raft").exists());
    wait_for_mode(&rebooted.runtime, "quorum lost: members {0} restarted without stable state")
        .await?;
    drop(rebooted.stop().await);
    Ok(())
}

/// A clean shutdown proves the state the node stopped with, not an earlier copy
/// of its disk: booting a copy taken before later writes finds a proof that does
/// not match it, so the node rejoins as incarnation 2. The copy is taken at a
/// clean shutdown, since copying a running node's disk is not a consistent state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_proof_of_later_state_does_not_resume_earlier_copy() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 1).await?.remove(0);
    let node = Running::boot(config.clone()).await?;
    wait_for_runtime_leader(&node.runtime).await?;
    let client_id = registered_session(&node.runtime).await?;
    node.runtime.propose(put_command(client_id, 1, false)).await?;
    let runtime = node.stop().await;
    runtime.shutdown().await?;
    drop(runtime);
    let epoch = dir.path().join("epoch");
    copy_dir(&data_dir(&config), &epoch)?;

    let resumed = Running::boot(config.clone()).await?;
    assert_eq!(MemberId::first(Slot(0)), resumed.runtime.member());
    wait_for_runtime_leader(&resumed.runtime).await?;
    resumed.runtime.propose(put_command(client_id, 2, false)).await?;
    let runtime = resumed.stop().await;
    runtime.shutdown().await?;
    drop(runtime);

    fs::remove_dir_all(data_dir(&config))?;
    copy_dir(&epoch, &data_dir(&config))?;
    let rebooted = Running::boot(config.clone()).await?;
    assert_eq!(MemberId::new(Slot(0), 2), rebooted.runtime.member());
    drop(rebooted.stop().await);
    Ok(())
}

/// Fresh rollback-mode nodes form a cluster; a member restored from an earlier
/// copy of its disk rejoins as incarnation 2 and replaces its old identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_rolled_back_member_is_replaced() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let configs = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 3).await?;
    let mut nodes = Vec::new();
    for config in &configs {
        nodes.push(Some(Running::boot(config.clone()).await?));
    }
    let runtimes = nodes.iter().flatten().map(|node| node.runtime.clone()).collect::<Vec<_>>();
    let leader = wait_for_cluster_leader(&runtimes, &[0, 1, 2]).await?;
    let client_id = registered_session(&runtimes[leader]).await?;
    runtimes[leader].propose(put_command(client_id, 1, false)).await?;
    let states = nodes.iter().flatten().map(|node| node.state.clone()).collect::<Vec<_>>();
    wait_for_replicated_key(&states).await?;

    let victim = (leader + 1) % 3;
    let stopped = nodes[victim].take().ok_or_else(|| anyhow::anyhow!("victim is not running"))?;
    drop(stopped.stop().await);
    let epoch = dir.path().join("epoch");
    copy_dir(&data_dir(&configs[victim]), &epoch)?;
    let mut replace = put_command(client_id, 2, false);
    if let KvCommand::Put { body, .. } = &mut replace {
        *body = b"after the epoch".to_vec();
    }
    runtimes[leader].propose(replace).await?;
    fs::remove_dir_all(data_dir(&configs[victim]))?;
    copy_dir(&epoch, &data_dir(&configs[victim]))?;

    let rejoined = Running::boot(configs[victim].clone()).await?;
    let slot = Slot(u32::try_from(victim)?);
    assert_eq!(MemberId::new(slot, 2), rejoined.runtime.member());
    let mut expected = (0..3u32).map(|slot| MemberId::first(Slot(slot)).node()).collect::<Vec<_>>();
    expected[victim] = MemberId::new(slot, 2).node();
    wait_for_voters(&runtimes[leader], &expected).await?;
    wait_for_stale_removed(&data_dir(&configs[victim])).await?;
    wait_for_body(&rejoined.state, b"after the epoch").await?;
    drop(rejoined.stop().await);
    for node in nodes.into_iter().flatten() {
        drop(node.stop().await);
    }
    Ok(())
}

/// One node's driver and servers, aborted together to simulate a crash.
pub(super) struct Running {
    pub(super) runtime: Arc<RaftRuntime>,
    pub(super) state: Arc<RwLock<KvState>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Running {
    pub(super) async fn boot(config: NodeConfig) -> Result<Self> {
        let raft = TcpListener::bind(config.raft_addr).await?;
        let client = TcpListener::bind(config.client_addr).await?;
        let state = Arc::new(RwLock::new(KvState::new()));
        let runtime = Arc::new(RaftRuntime::open(config.clone(), state.clone()).await?);
        let api = Arc::new(KvApi::new(state.clone(), runtime.clone()));
        let raft_app = raft_app(runtime.clone());
        let driver = runtime.clone();
        let tasks = vec![
            tokio::spawn(async move { drop(axum::serve(raft, raft_app).await) }),
            tokio::spawn(async move { drop(axum::serve(client, kv_app(api)).await) }),
            tokio::spawn(async move { drop(driver.run().await) }),
        ];
        Ok(Self { runtime, state, tasks })
    }

    /// Abort every task and return the runtime, which no task holds any more.
    pub(super) async fn stop(self) -> Arc<RaftRuntime> {
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks {
            let _ = task.await;
        }
        self.runtime
    }
}

pub(super) async fn rollback_configs(
    dir: &std::path::Path,
    store: &Arc<InMemory>,
    size: u32,
) -> Result<Vec<NodeConfig>> {
    let mut addrs = Vec::new();
    for _ in 0..size {
        addrs.push((free_addr().await?, free_addr().await?));
    }
    let peers =
        (0..size).map(Slot).zip(addrs.iter().map(|addr| addr.0)).collect::<BTreeMap<_, _>>();
    let client_peers: BTreeMap<_, _> =
        (0..size).map(Slot).zip(addrs.iter().map(|addr| addr.1)).collect();
    let rollback = Rollback {
        counter: IncarnationStore::new(store.clone(), "counters".into(), "test".to_owned()),
        admin_token: None,
    };
    let mut configs = Vec::new();
    for (slot, (raft_addr, client_addr)) in (0..size).map(Slot).zip(addrs) {
        let mut config = test_config(&dir.join(slot.to_string()));
        config.slot = slot;
        config.raft_addr = raft_addr;
        config.client_addr = client_addr;
        config.peers.clone_from(&peers);
        config.client_peers.clone_from(&client_peers);
        config.consensus = crate::raft_config(slot);
        config.durability = Durability::Rollback(rollback.clone());
        configs.push(config);
    }
    Ok(configs)
}

async fn free_addr() -> Result<SocketAddr> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?.local_addr()?)
}

pub(super) fn data_dir(config: &NodeConfig) -> std::path::PathBuf {
    std::path::PathBuf::from(config.storage.data_dir.as_str())
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to.join(entry.file_name()))?;
        } else {
            fs::copy(entry.path(), to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

pub(super) async fn wait_for_mode(runtime: &RaftRuntime, prefix: &str) -> Result<()> {
    for _ in 0..300 {
        if runtime.mode().await.starts_with(prefix) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("mode never became `{prefix}`, it is `{}`", runtime.mode().await)
}

pub(super) async fn wait_for_voters(
    runtime: &RaftRuntime,
    expected: &[basisdb_raft::NodeId],
) -> Result<()> {
    for _ in 0..1000 {
        let configuration = runtime.configuration().await;
        let voters = configuration.voters().collect::<Vec<_>>();
        if !configuration.is_joint() && voters == expected {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("voters never became {expected:?}: {:?}", runtime.configuration().await)
}

async fn wait_for_body(state: &RwLock<KvState>, body: &[u8]) -> Result<()> {
    let name = KvName::new("test", "key")?;
    for _ in 0..500 {
        if state.read().await.record(&name)?.is_some_and(|record| record.body == body) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("the rejoined member never received the write it missed")
}

async fn wait_for_stale_removed(dir: &std::path::Path) -> Result<()> {
    for _ in 0..500 {
        if !dir.join("stale-1").exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("stale state outlived the member's voting entry")
}
