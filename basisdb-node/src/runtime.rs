//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Async driver for the pure Raft state machine.
//!
//! Every step is serialized with its WAL. Persistent state is synced before
//! network effects are released, then committed commands are applied in order.

mod identity;
mod propose;
mod read;
mod snapshot;

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use basisdb_raft::raft::{Effects, Message, SendSnapshot};
use basisdb_raft::{Command, CompactError, Configuration, LogIndex, NodeId, RaftNode};
use connectrpc::ConnectError;
use thiserror::Error;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio::time::{Duration, Instant, sleep_until};
use tracing::info;

use crate::command::{KvApplyResult, KvCommand, KvEntry, KvState};
use crate::config::NodeConfig;
use crate::incarnation::{Boot, IncarnationError, MemberId, digest};
use crate::snapshot::SnapshotError;
use crate::store::{RaftStore, StoreError};
use crate::transport::{PeerTransport, SnapshotReport};
use identity::{lock_std, retire};
use propose::{PendingProposal, lock_waiters};
use snapshot::restore_snapshot;

const TICK_INTERVAL: Duration = Duration::from_millis(1);
const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub(crate) enum RuntimeError {
    #[error("cluster peers do not map slot {slot} to its Raft address {raft_addr}")]
    InvalidSelfPeer { slot: crate::incarnation::Slot, raft_addr: std::net::SocketAddr },
    #[error("cluster peers contain duplicate Raft address {address}")]
    DuplicatePeerAddress { address: std::net::SocketAddr },
    #[error("storage.snapshot_entries must be at least 1")]
    ZeroSnapshotEntries,
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error(transparent)]
    Compact(#[from] CompactError),
    #[error(transparent)]
    Incarnation(#[from] IncarnationError),
    #[error("moving unproven Raft state to {dir} failed")]
    Retire {
        dir: std::path::PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("snapshot at index {snapshot} is behind the Raft log's snapshot at index {log}")]
    SnapshotBehindLog { snapshot: LogIndex, log: LogIndex },
    #[error("Raft runtime previously failed")]
    Failed,
}

#[derive(Debug, Error)]
pub(crate) enum MessageError {
    #[error("Raft message addressed to {actual}, expected {expected}")]
    WrongRecipient { expected: NodeId, actual: NodeId },
    #[error("Raft message sender {sender} is not in the cluster")]
    UnknownSender { sender: NodeId },
    #[error("Raft message claims this node's slot as its sender")]
    SelfMessage,
}

struct RaftMachine {
    node: RaftNode,
    store: RaftStore,
}

pub(crate) struct RaftRuntime {
    config: NodeConfig,
    member: MemberId,
    /// The incarnation whose state this boot retired, until this member is a voter.
    stale: Option<u32>,
    /// Why this rejoining boot is not yet a member, reported as its mode.
    quorum_lost: StdMutex<Option<String>>,
    machine: Mutex<RaftMachine>,
    state: Arc<RwLock<KvState>>,
    waiters: Arc<StdMutex<HashMap<LogIndex, PendingProposal>>>,
    queue: StdMutex<Vec<PendingProposal>>,
    flush: Notify,
    next_proposal_id: AtomicU64,
    transport: PeerTransport,
    failed: AtomicBool,
    /// Held while a received snapshot streams into `snapshot/incoming`.
    incoming: Mutex<()>,
    /// Outcomes of snapshot transfers, which only Raft's report moves a follower past.
    snapshot_reports: Mutex<UnboundedReceiver<SnapshotReport>>,
    /// Woken after every step, so reads and membership changes waiting on
    /// commit or a read-index round re-check without polling.
    progress: Notify,
}

impl RaftRuntime {
    /// Decide which member this boot is, open the WAL and the snapshot file,
    /// and load the snapshot into `state`. Nothing votes or acks before this returns.
    pub(crate) async fn open(
        config: NodeConfig,
        state: Arc<RwLock<KvState>>,
    ) -> Result<Self, RuntimeError> {
        validate_config(&config)?;
        // A joining node starts with no voters and learns its configuration from the leader's log.
        let voters = if config.join {
            Vec::new()
        } else {
            config.peers.keys().map(|slot| MemberId::first(*slot).node()).collect()
        };
        let initial = RaftNode::new(config.consensus.clone(), &voters);
        let mut store = RaftStore::open(&config.raft_dir(), initial.persistent().clone())?;
        let boot = config.durability.boot(config.slot, &digest(store.persistent())?).await?;
        let member = boot.member();
        info!(%member, ?boot, "decided Raft member");
        let mut consensus = config.consensus.clone();
        consensus.id = member.node();
        let stale = match boot {
            Boot::Fresh(_) | Boot::Resume(_) => None,
            Boot::Rejoin { stale, .. } => {
                drop(store);
                retire(&config, stale)?;
                let empty = RaftNode::new(consensus.clone(), &[]);
                store = RaftStore::open(&config.raft_dir(), empty.persistent().clone())?;
                Some(stale)
            }
        };
        let mut persistent = store.persistent().clone();
        if let Some((meta, restored)) = crate::snapshot::read(&config.snapshot_dir())? {
            restore_snapshot(&mut persistent, meta)?;
            *state.write().await = restored;
        }
        let node = RaftNode::restore(consensus, persistent);
        let (report_sender, snapshot_reports) = unbounded_channel();
        let transport =
            PeerTransport::new(config.raft_key.clone(), config.snapshot_chunk_delay, report_sender);
        // Addresses the log replicated override the configured ones.
        for (slot, addr) in config.peers.iter().chain(&state.read().await.peers) {
            transport.add(*slot, *addr);
        }
        Ok(Self {
            config,
            member,
            stale,
            quorum_lost: StdMutex::new(None),
            machine: Mutex::new(RaftMachine { node, store }),
            state,
            waiters: Arc::new(StdMutex::new(HashMap::new())),
            queue: StdMutex::new(Vec::new()),
            flush: Notify::new(),
            next_proposal_id: AtomicU64::new(1),
            transport,
            failed: AtomicBool::new(false),
            incoming: Mutex::new(()),
            snapshot_reports: Mutex::new(snapshot_reports),
            progress: Notify::new(),
        })
    }

    /// Drive the clock, the proposal flusher, snapshot reports and any rejoin until one fails.
    pub(crate) async fn run(self: Arc<Self>) -> Result<(), RuntimeError> {
        tokio::try_join!(
            self.clone().tick_forever(),
            self.clone().flush_proposals(),
            self.clone().report_snapshots(),
            self.rejoin()
        )?;
        Ok(())
    }

    async fn report_snapshots(self: Arc<Self>) -> Result<(), RuntimeError> {
        let mut reports = self.snapshot_reports.lock().await;
        while let Some((to, outcome)) = reports.recv().await {
            self.ensure_healthy()?;
            self.machine.lock().await.node.report_snapshot(to, outcome);
        }
        Ok(())
    }

    async fn tick_forever(self: Arc<Self>) -> Result<(), RuntimeError> {
        let mut next_tick = Instant::now() + TICK_INTERVAL;
        loop {
            sleep_until(next_tick).await;
            let now = Instant::now();
            let mut ticks = 0;
            // Count elapsed intervals, because one tick per late wake undercounts a stall.
            while next_tick <= now {
                next_tick += TICK_INTERVAL;
                ticks += 1;
            }
            self.tick(ticks).await?;
        }
    }

    pub(crate) async fn step(&self, message: Message) -> Result<(), RuntimeError> {
        self.ensure_healthy()?;
        let mut machine = self.machine.lock().await;
        let was_leader = machine.node.is_leader();
        let effects = machine.node.step(message);
        self.handle_effects(&mut machine, effects, was_leader)
            .await
            .map_err(|error| self.fail(error))
    }

    pub(crate) fn validate_message(&self, message: &Message) -> Result<(), MessageError> {
        if message.to != self.member.node() {
            return Err(MessageError::WrongRecipient {
                expected: self.member.node(),
                actual: message.to,
            });
        }
        if MemberId::from(message.from).slot() == self.config.slot {
            return Err(MessageError::SelfMessage);
        }
        if !self.transport.contains(message.from) {
            return Err(MessageError::UnknownSender { sender: message.from });
        }
        Ok(())
    }

    pub(crate) fn transport(&self) -> &PeerTransport {
        &self.transport
    }

    pub(crate) fn verify_signature(&self, body: &[u8], signature: &str) -> bool {
        self.config.raft_key.verify(body, signature)
    }

    pub(crate) async fn configuration(&self) -> Configuration {
        self.machine.lock().await.node.configuration()
    }

    pub(crate) async fn mode(&self) -> String {
        if let Some(quorum_lost) = lock_std(&self.quorum_lost).clone() {
            return quorum_lost;
        }
        let machine = self.machine.lock().await;
        if machine.node.is_leader() {
            "leader"
        } else if machine.node.is_candidate() {
            "candidate"
        } else if machine.node.is_precandidate() {
            "precandidate"
        } else {
            "follower"
        }
        .to_owned()
    }

    async fn tick(&self, ticks: u64) -> Result<(), RuntimeError> {
        self.ensure_healthy()?;
        let mut machine = self.machine.lock().await;
        let was_leader = machine.node.is_leader();
        let mut effects = Effects::none();
        for _ in 0..ticks {
            effects = effects.merge(machine.node.tick());
        }
        self.handle_effects(&mut machine, effects, was_leader)
            .await
            .map_err(|error| self.fail(error))
    }

    /// Only a leader's own effects leave before their fsync (§10.2.1); a vote or an ack never does
    /// (Figure 3.1, State: "Updated on stable storage before responding to RPCs"; §3.8).
    async fn handle_effects(
        &self,
        machine: &mut RaftMachine,
        mut effects: Effects,
        was_leader: bool,
    ) -> Result<(), RuntimeError> {
        loop {
            let parallel = was_leader && machine.node.is_leader();
            if effects.persist && !parallel {
                machine.store.save(machine.node.persistent())?;
            }
            self.send_snapshots(&machine.node, effects.send_snapshots);
            for message in effects.messages {
                self.transport.send(message);
            }
            if effects.persist && parallel {
                machine.store.save(machine.node.persistent())?;
            }
            // With parallel disk write, a leader's own log counts toward commit only once synced
            // (§10.2.1: the leader's match index marks the latest entry durably on its disk).
            if effects.persist && machine.node.is_leader() {
                let written = machine.node.persistent().log.last_index();
                effects = machine.node.disk_write_complete(written);
                continue;
            }
            self.apply_committed(&mut machine.node).await;
            let Some(compacted) = self.take_snapshot_if_due(&mut machine.node).await? else {
                break;
            };
            effects = compacted;
        }
        self.progress.notify_waiters();
        Ok(())
    }

    fn send_snapshots(&self, node: &RaftNode, snapshots: Vec<SendSnapshot>) {
        let path = crate::snapshot::current_path(&self.config.snapshot_dir());
        for snapshot in snapshots {
            self.transport.send_snapshot(snapshot.to, node.id(), node.term(), path.clone());
        }
    }

    // Figure 3.1, All Servers: apply committed entries in log order (§3.5).
    async fn apply_committed(&self, node: &mut RaftNode) {
        loop {
            let Some(entry) = node.committed().next() else {
                break;
            };
            let result = self.apply_command(entry.index, &entry.command).await;
            node.advance(entry.index);
            self.complete_waiter(entry.index, &entry.command, result);
        }
        // Config and no-op entries carry no command, so the iterator skips
        // them. Advancing past them is what lets read_index_ready see them
        // applied.
        let commit = node.commit_index();
        node.advance(commit);
    }

    async fn apply_command(
        &self,
        index: LogIndex,
        command: &Command,
    ) -> Result<KvApplyResult, ConnectError> {
        let entry: KvEntry = serde_json::from_slice(&command.0)
            .map_err(|_| ConnectError::internal("invalid Raft command payload"))?;
        let route = match &entry.command {
            KvCommand::SetPeer { slot, raft_addr, .. } => Some((*slot, *raft_addr)),
            _ => None,
        };
        let result = self.state.write().await.apply(index, entry);
        if let (Some((slot, raft_addr)), Ok(_)) = (route, &result) {
            self.transport.add(slot, raft_addr);
        }
        result
    }

    fn complete_waiter(
        &self,
        index: LogIndex,
        command: &Command,
        result: Result<KvApplyResult, ConnectError>,
    ) {
        if let Some(pending) = lock_waiters(&self.waiters).remove(&index) {
            pending.complete(command, result);
        }
    }

    pub(crate) fn knows_peer(&self, id: NodeId) -> bool {
        self.transport.contains(id)
    }

    fn ensure_healthy(&self) -> Result<(), RuntimeError> {
        if self.failed.load(Ordering::Acquire) { Err(RuntimeError::Failed) } else { Ok(()) }
    }

    fn fail(&self, error: RuntimeError) -> RuntimeError {
        self.failed.store(true, Ordering::Release);
        error
    }
}

fn validate_config(config: &NodeConfig) -> Result<(), RuntimeError> {
    if config.snapshot_entries == 0 {
        return Err(RuntimeError::ZeroSnapshotEntries);
    }
    if config.peers.get(&config.slot) != Some(&config.raft_addr) {
        return Err(RuntimeError::InvalidSelfPeer {
            slot: config.slot,
            raft_addr: config.raft_addr,
        });
    }
    let mut addresses = HashSet::new();
    if let Some(address) = config.peers.values().find(|address| !addresses.insert(**address)) {
        return Err(RuntimeError::DuplicatePeerAddress { address: *address });
    }
    Ok(())
}

fn not_leader(leader_hint: Option<NodeId>) -> ConnectError {
    match leader_hint {
        Some(leader) => {
            ConnectError::failed_precondition(format!("not leader; leader is {}", leader.0))
        }
        None => ConnectError::failed_precondition("not leader; leader unknown"),
    }
}

fn runtime_connect_error(error: &RuntimeError) -> ConnectError {
    ConnectError::internal(format!("Raft runtime failed: {error}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::{Ipv4Addr, SocketAddr};

    use basisdb_core::SharedString;
    use basisdb_proto::generated::basisdb::kv::v1::RegisterSessionResponse;
    use basisdb_storage::StorageOptions;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use crate::RaftKey;
    use crate::config::StoreConfig;
    use crate::incarnation::{Durability, Slot};

    use super::*;

    #[tokio::test]
    async fn invariant_log_overwrite_cannot_complete_a_different_proposal() {
        let (sender, receiver) = oneshot::channel();
        let pending = PendingProposal { id: 1, command: b"original".to_vec(), sender };

        pending.complete(
            &Command(b"replacement".to_vec()),
            Ok(KvApplyResult::RegisterSession(RegisterSessionResponse::default())),
        );

        assert!(receiver.await.unwrap().is_err());
    }

    #[test]
    fn invariant_runtime_identity_is_unambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.raft_addr.set_port(19_092);
        assert!(matches!(validate_config(&config), Err(RuntimeError::InvalidSelfPeer { .. })));

        let mut config = test_config(dir.path());
        config.peers.insert(Slot(1), config.raft_addr);
        assert!(matches!(validate_config(&config), Err(RuntimeError::DuplicatePeerAddress { .. })));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invariant_cancelled_delivery_does_not_reapply_a_command() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let state = Arc::new(RwLock::new(KvState::new()));
        let runtime = Arc::new(RaftRuntime::open(config, state.clone()).await.unwrap());
        let driver = tokio::spawn(runtime.clone().run());
        timeout(Duration::from_secs(1), async {
            while runtime.mode().await != "leader" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let state_guard = state.write().await;
        let proposing = tokio::spawn({
            let runtime = runtime.clone();
            async move { runtime.propose(KvCommand::RegisterSession).await }
        });
        timeout(Duration::from_secs(1), async {
            loop {
                if !runtime.waiters.lock().unwrap().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let waiters = runtime.waiters.clone();
        let (locked_sender, locked_receiver) = std::sync::mpsc::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::channel();
        let lock_thread = std::thread::spawn(move || {
            let _guard = lock_waiters(&waiters);
            locked_sender.send(()).unwrap();
            release_receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        });
        locked_receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        drop(state_guard);
        let applied_guard = timeout(Duration::from_secs(1), state.read()).await.unwrap();

        proposing.abort();
        drop(applied_guard);
        release_sender.send(()).unwrap();
        lock_thread.join().unwrap();
        let _ = proposing.await;
        assert!(runtime.waiters.lock().unwrap().is_empty());

        let result = runtime.propose(KvCommand::RegisterSession).await.unwrap();
        let KvApplyResult::RegisterSession(response) = result else {
            panic!("session proposal returned the wrong result");
        };
        assert_eq!(2, response.client_id);
        driver.abort();
    }

    fn test_config(path: &std::path::Path) -> NodeConfig {
        let slot = Slot(0);
        let raft_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 19_091));
        NodeConfig {
            slot,
            client_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 19_090)),
            raft_addr,
            peers: BTreeMap::from([(slot, raft_addr)]),
            raft_key: RaftKey::from_hex(&"01".repeat(32)).unwrap(),
            storage: StorageOptions {
                name: SharedString::literal("test"),
                data_dir: SharedString::from(path.to_string_lossy()),
            },
            consensus: crate::raft_config(slot),
            durability: Durability::Stable,
            join: false,
            snapshot_entries: 8192,
            sql_addr: None,
            snapshot_chunk_delay: Duration::ZERO,
            store: StoreConfig::default(),
        }
    }
}
