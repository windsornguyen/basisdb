//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Rollback-mode boots against an in-memory incarnation store.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Result, bail};
use fs_err as fs;
use object_store::memory::InMemory;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;

use super::{
    outcome_unknown, put_command, registered_session, test_config, wait_for_cluster_leader,
    wait_for_replicated_key, wait_for_runtime_leader,
};
use crate::command::{KvApplyResult, KvCommand, KvState};
use crate::config::NodeConfig;
use crate::incarnation::{Durability, IncarnationStore, MemberId, Rollback, Slot};
use crate::range::{RangeId, Ranges};
use crate::runtime::RaftRuntime;
use crate::service::{KvApi, kv_app};
use crate::transport::raft_app;
use crate::v1::KvName;

/// A clean shutdown's proof resumes one boot as the same member; a second boot
/// from the same epoch finds the proof consumed and must rejoin as a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_clean_shutdown_resumes_exactly_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (configs, sockets) = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 1)?;
    let (config, sockets) = (configs[0].clone(), &sockets[0]);
    let node = Running::boot(config.clone(), sockets).await?;
    wait_for_runtime_leader(&node.runtime).await?;
    let client_id = registered_session(&node.runtime).await?;
    node.runtime.propose(put_command(client_id, 1, false)).await?;
    let runtime = node.stop().await?;
    runtime.shutdown().await?;
    drop(runtime);
    let epoch = dir.path().join("epoch");
    copy_dir(&data_dir(&config), &epoch)?;

    let resumed = Running::boot(config.clone(), sockets).await?;
    assert_eq!(MemberId::first(Slot(0)), resumed.runtime.member());
    wait_for_runtime_leader(&resumed.runtime).await?;
    resumed.runtime.read_index().await?;
    assert!(resumed.state.read().await.record(&KvName::new("test", "key")?)?.is_some());
    drop(resumed.stop().await?);

    fs::remove_dir_all(data_dir(&config))?;
    copy_dir(&epoch, &data_dir(&config))?;
    let rebooted = Running::boot(config.clone(), sockets).await?;
    assert_eq!(MemberId::new(Slot(0), 2), rebooted.runtime.member());
    assert!(data_dir(&config).join("stale-1/raft").exists());
    wait_for_mode(&rebooted.runtime, "quorum lost: members {0} restarted without stable state")
        .await?;
    drop(rebooted.stop().await?);
    Ok(())
}

/// A clean shutdown proves the state the node stopped with, not an earlier copy
/// of its disk: booting a copy taken before later writes finds a proof that does
/// not match it, so the node rejoins as incarnation 2. The copy is taken at a
/// clean shutdown, since copying a running node's disk is not a consistent state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_proof_of_later_state_does_not_resume_earlier_copy() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (configs, sockets) = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 1)?;
    let (config, sockets) = (configs[0].clone(), &sockets[0]);
    let node = Running::boot(config.clone(), sockets).await?;
    wait_for_runtime_leader(&node.runtime).await?;
    let client_id = registered_session(&node.runtime).await?;
    node.runtime.propose(put_command(client_id, 1, false)).await?;
    let runtime = node.stop().await?;
    runtime.shutdown().await?;
    drop(runtime);
    let epoch = dir.path().join("epoch");
    copy_dir(&data_dir(&config), &epoch)?;

    let resumed = Running::boot(config.clone(), sockets).await?;
    assert_eq!(MemberId::first(Slot(0)), resumed.runtime.member());
    wait_for_runtime_leader(&resumed.runtime).await?;
    resumed.runtime.propose(put_command(client_id, 2, false)).await?;
    let runtime = resumed.stop().await?;
    runtime.shutdown().await?;
    drop(runtime);

    fs::remove_dir_all(data_dir(&config))?;
    copy_dir(&epoch, &data_dir(&config))?;
    let rebooted = Running::boot(config.clone(), sockets).await?;
    assert_eq!(MemberId::new(Slot(0), 2), rebooted.runtime.member());
    drop(rebooted.stop().await?);
    Ok(())
}

/// Fresh rollback-mode nodes form a cluster; a member restored from an earlier
/// copy of its disk rejoins as incarnation 2 and replaces its old identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_rolled_back_member_is_replaced() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (configs, sockets) = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 3)?;
    let mut nodes = Vec::new();
    for (config, sockets) in configs.iter().zip(&sockets) {
        nodes.push(Some(Running::boot(config.clone(), sockets).await?));
    }
    let runtimes = nodes.iter().flatten().map(|node| node.runtime.clone()).collect::<Vec<_>>();
    let client_id = write_key_on_leader(&runtimes, &[0, 1, 2]).await?;
    let leader = wait_for_cluster_leader(&runtimes, &[0, 1, 2]).await?;
    let states = nodes.iter().flatten().map(|node| node.state.clone()).collect::<Vec<_>>();
    wait_for_replicated_key(&states).await?;

    let victim = (leader + 1) % 3;
    let stopped = nodes[victim].take().ok_or_else(|| anyhow::anyhow!("victim is not running"))?;
    drop(stopped.stop().await?);
    let epoch = dir.path().join("epoch");
    copy_dir(&data_dir(&configs[victim]), &epoch)?;
    let mut replace = put_command(client_id, 2, false);
    if let KvCommand::Put { body, .. } = &mut replace {
        *body = b"after the epoch".to_vec();
    }
    let survivors: Vec<usize> = (0..3).filter(|node| *node != victim).collect();
    propose_on_leader(&runtimes, &survivors, replace).await?;
    fs::remove_dir_all(data_dir(&configs[victim]))?;
    copy_dir(&epoch, &data_dir(&configs[victim]))?;

    let rejoined = Running::boot(configs[victim].clone(), &sockets[victim]).await?;
    let slot = Slot(u32::try_from(victim)?);
    assert_eq!(MemberId::new(slot, 2), rejoined.runtime.member());
    let mut expected = (0..3u32).map(|slot| MemberId::first(Slot(slot)).node()).collect::<Vec<_>>();
    expected[victim] = MemberId::new(slot, 2).node();
    wait_for_voters(&runtimes[leader], &expected).await?;
    wait_for_stale_removed(&data_dir(&configs[victim])).await?;
    wait_for_body(&rejoined.state, b"after the epoch").await?;
    drop(rejoined.stop().await?);
    for node in nodes.into_iter().flatten() {
        drop(node.stop().await?);
    }
    Ok(())
}

/// Propose `command` on whichever of `nodes` leads, again after leadership
/// moves. The command carries a session, so one that committed before the
/// move applies once.
async fn propose_on_leader(
    runtimes: &[Arc<RaftRuntime>],
    nodes: &[usize],
    command: KvCommand,
) -> Result<KvApplyResult> {
    for _ in 0..20 {
        let leader = wait_for_cluster_leader(runtimes, nodes).await?;
        match runtimes[leader].propose(command.clone()).await {
            Ok(applied) => return Ok(applied),
            Err(error)
                if outcome_unknown(&error)
                    || error
                        .message
                        .as_deref()
                        .is_some_and(|text| text.starts_with("not leader")) => {}
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("the leader kept moving")
}

/// A member whose machine is recreated with an empty disk, as when a node is
/// replaced, finds its slot's counter without a proof, rejoins as incarnation
/// 2, and is swapped in for its old identity, then holds what it never saw.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_member_recreated_with_an_empty_disk_rejoins() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (configs, sockets) = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 3)?;
    let mut nodes = Vec::new();
    for (config, sockets) in configs.iter().zip(&sockets) {
        nodes.push(Some(Running::boot(config.clone(), sockets).await?));
    }
    let runtimes = nodes.iter().flatten().map(|node| node.runtime.clone()).collect::<Vec<_>>();
    write_key_on_leader(&runtimes, &[0, 1, 2]).await?;
    let leader = wait_for_cluster_leader(&runtimes, &[0, 1, 2]).await?;
    let states = nodes.iter().flatten().map(|node| node.state.clone()).collect::<Vec<_>>();
    wait_for_replicated_key(&states).await?;

    let victim = (leader + 1) % 3;
    let stopped = nodes[victim].take().ok_or_else(|| anyhow::anyhow!("victim is not running"))?;
    drop(stopped.stop().await?);
    fs::remove_dir_all(PathBuf::from(configs[victim].storage.data_dir.as_str()))?;

    let rejoined = Running::boot(configs[victim].clone(), &sockets[victim]).await?;
    let slot = Slot(u32::try_from(victim)?);
    assert_eq!(MemberId::new(slot, 2), rejoined.runtime.member());
    let mut expected = (0..3u32).map(|slot| MemberId::first(Slot(slot)).node()).collect::<Vec<_>>();
    expected[victim] = MemberId::new(slot, 2).node();
    let survivors: Vec<usize> = (0..3).filter(|node| *node != victim).collect();
    let leader = wait_for_cluster_leader(&runtimes, &survivors).await?;
    wait_for_voters(&runtimes[leader], &expected).await?;
    wait_for_body(&rejoined.state, b"value").await?;
    drop(rejoined.stop().await?);
    for node in nodes.into_iter().flatten() {
        drop(node.stop().await?);
    }
    Ok(())
}

/// Every member shutting down cleanly at once, as a cell drain stops them
/// all, leaves each a proof, so every member resumes as itself and the
/// cluster elects again with everything it committed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_clean_reboot_of_every_member_resumes_the_cluster() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (configs, sockets) = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 3)?;
    let mut nodes = Vec::new();
    for (config, sockets) in configs.iter().zip(&sockets) {
        nodes.push(Running::boot(config.clone(), sockets).await?);
    }
    let runtimes = nodes.iter().map(|node| node.runtime.clone()).collect::<Vec<_>>();
    write_key_on_leader(&runtimes, &[0, 1, 2]).await?;
    let states = nodes.iter().map(|node| node.state.clone()).collect::<Vec<_>>();
    wait_for_replicated_key(&states).await?;
    drop((runtimes, states));

    // Each machine comes back with the disk it shut down with. Copies stand in
    // for those disks, since a stopped node's peer connections outlive it in
    // one process and keep its files open, where a real exit closes them.
    let mut rebooted = Vec::new();
    for (node, config) in nodes.into_iter().zip(&configs) {
        let runtime = node.stop().await?;
        runtime.shutdown().await?;
        let disk = PathBuf::from(format!("{}-rebooted", config.storage.data_dir.as_str()));
        copy_dir(&PathBuf::from(config.storage.data_dir.as_str()), &disk)?;
        let mut config = config.clone();
        config.storage.data_dir = disk.to_string_lossy().into_owned().into();
        rebooted.push(config);
    }

    let mut resumed = Vec::new();
    for (slot, (config, sockets)) in rebooted.iter().zip(&sockets).enumerate() {
        let node = Running::boot(config.clone(), sockets).await?;
        assert_eq!(MemberId::first(Slot(u32::try_from(slot)?)), node.runtime.member());
        resumed.push(node);
    }
    let runtimes = resumed.iter().map(|node| node.runtime.clone()).collect::<Vec<_>>();
    let leader = wait_for_cluster_leader(&runtimes, &[0, 1, 2]).await?;
    runtimes[leader].read_index().await?;
    let state = resumed[leader].state.read().await;
    assert!(state.record(&KvName::new("test", "key")?)?.is_some());
    drop(state);
    for node in resumed {
        drop(node.stop().await?);
    }
    Ok(())
}

/// Register a session and write the test key through whichever of `nodes`
/// leads, again after leadership moves, as a client following the leader would.
async fn write_key_on_leader(runtimes: &[Arc<RaftRuntime>], nodes: &[usize]) -> Result<u64> {
    let KvApplyResult::RegisterSession(session) =
        propose_on_leader(runtimes, nodes, KvCommand::RegisterSession).await?
    else {
        anyhow::bail!("session proposal returned the wrong result");
    };
    propose_on_leader(runtimes, nodes, put_command(session.client_id, 1, false)).await?;
    Ok(session.client_id)
}

/// One node's driver and servers, aborted together to simulate a crash.
pub(super) struct Running {
    pub(super) runtime: Arc<RaftRuntime>,
    pub(super) state: Arc<RwLock<KvState>>,
    tasks: Vec<JoinHandle<()>>,
    sockets: Arc<Sockets>,
}

impl Running {
    pub(super) async fn boot(config: NodeConfig, sockets: &Arc<Sockets>) -> Result<Self> {
        let (raft, client) = sockets.listeners().await?;
        let (ranges, runtime, state) = Ranges::open_first(&config).await?;
        let api = Arc::new(KvApi::new(ranges.clone()));
        let raft_app = raft_app(ranges.clone());
        let driver = runtime.clone();
        let tasks = vec![
            tokio::spawn(async move { drop(axum::serve(raft, raft_app).await) }),
            tokio::spawn(async move { drop(axum::serve(client, kv_app(api)).await) }),
            tokio::spawn(async move { drop(driver.run().await) }),
        ];
        Ok(Self { runtime, state, tasks, sockets: sockets.clone() })
    }

    /// Abort every task, refuse connections until the next boot, and return
    /// the runtime, which no task holds any more.
    pub(super) async fn stop(self) -> Result<Arc<RaftRuntime>> {
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks {
            let _ = task.await;
        }
        self.sockets.refuse()?;
        Ok(self.runtime)
    }
}

/// A node's listening sockets, bound once for the whole test. A port taken
/// by binding `:0` and released would be free for any parallel test to take
/// before the node binds it again, so every boot serves on copies of these.
/// While the node is down, refusers accept and close each connection at
/// once, as the closed port of a dead process refuses it.
pub(super) struct Sockets {
    raft: std::net::TcpListener,
    client: std::net::TcpListener,
    refusers: StdMutex<Vec<JoinHandle<()>>>,
}

impl Sockets {
    fn bind() -> Result<Arc<Self>> {
        let raft = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let client = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        raft.set_nonblocking(true)?;
        client.set_nonblocking(true)?;
        Ok(Arc::new(Self { raft, client, refusers: StdMutex::new(Vec::new()) }))
    }

    fn addrs(&self) -> Result<(SocketAddr, SocketAddr)> {
        Ok((self.raft.local_addr()?, self.client.local_addr()?))
    }

    /// Copies of the Raft and client sockets for one boot, once no refuser accepts on them.
    async fn listeners(&self) -> Result<(TcpListener, TcpListener)> {
        let refusers = std::mem::take(&mut *lock(&self.refusers));
        for refuser in &refusers {
            refuser.abort();
        }
        for refuser in refusers {
            let _ = refuser.await;
        }
        Ok((copy(&self.raft)?, copy(&self.client)?))
    }

    fn refuse(&self) -> Result<()> {
        let mut refusers = lock(&self.refusers);
        for socket in [&self.raft, &self.client] {
            let listener = copy(socket)?;
            refusers.push(tokio::spawn(async move {
                while let Ok((connection, _)) = listener.accept().await {
                    drop(connection);
                }
            }));
        }
        Ok(())
    }
}

fn copy(socket: &std::net::TcpListener) -> Result<TcpListener> {
    Ok(TcpListener::from_std(socket.try_clone()?)?)
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(_poisoned) => std::process::abort(),
    }
}

/// Configs of a rollback-mode cluster of `size`, and each node's sockets.
pub(super) fn rollback_configs(
    dir: &std::path::Path,
    store: &Arc<InMemory>,
    size: u32,
) -> Result<(Vec<NodeConfig>, Vec<Arc<Sockets>>)> {
    let sockets = (0..size).map(|_| Sockets::bind()).collect::<Result<Vec<_>>>()?;
    let addrs = sockets.iter().map(|sockets| sockets.addrs()).collect::<Result<Vec<_>>>()?;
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
    Ok((configs, sockets))
}

/// The directory of the node's one range, which holds its Raft state.
pub(super) fn data_dir(config: &NodeConfig) -> std::path::PathBuf {
    std::path::PathBuf::from(config.for_range(RangeId(1)).storage.data_dir.as_str())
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
    expected: &[dedalus_raft::NodeId],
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
