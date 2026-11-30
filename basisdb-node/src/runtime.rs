//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Async driver for the pure Raft state machine.
//!
//! Every step is serialized with its WAL. Persistent state is synced before
//! network effects are released, then committed commands are applied in order.

mod identity;
mod jobs;
mod propose;
mod read;
mod snapshot;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

use basisdb_proto::generated::basisdb::kv::v1::NotLeader;
use connectrpc::{ConnectError, ErrorDetail};
use dedalus_raft::raft::Persistent;
use dedalus_raft::raft::{Effects, Message};
use dedalus_raft::{Command, CompactError, Configuration, LogIndex, NodeId, RaftNode};
use prometheus_client::metrics::histogram::Histogram;
use thiserror::Error;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Mutex, Notify, RwLock, watch};
use tokio::time::{Duration, Instant, sleep_until};
use tracing::info;

use crate::command::{KvApplyResult, KvCommand, KvEntry, KvState};
use crate::config::NodeConfig;
use crate::incarnation::{Boot, IncarnationError, MemberId, Slot};
use crate::metrics::Progress;
use crate::range::RangeId;
use crate::snapshot::{Image, SnapshotError};
use crate::store::{RaftStore, RaftWal, Staged, StoreError};
use crate::transport::{PeerTransport, SnapshotReport};
use crate::watch::Changes;
pub(crate) use identity::lock_std;
use identity::retire;
use jobs::{Applying, Job};
use propose::PendingProposal;
pub(crate) use snapshot::restore_snapshot;

const TICK_INTERVAL: Duration = Duration::from_millis(1);
const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(5);
/// The Connect type name of the detail on every not-leader refusal.
const NOT_LEADER_TYPE: &str = "basisdb.kv.v1.NotLeader";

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
    #[error("the store cannot pin its watermark for a snapshot")]
    Pin(#[from] basisdb_mvcc::VersionError),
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
    #[error("a blocking Raft runtime task panicked")]
    WorkerPanicked,
    #[error("this range's runtime is already running")]
    AlreadyRunning,
}

#[derive(Debug, Error)]
pub(crate) enum MessageError {
    #[error("Raft message addressed to {actual}, expected {expected}")]
    WrongRecipient { expected: NodeId, actual: NodeId },
    #[error("Raft message claims this node's slot as its sender")]
    SelfMessage,
}

struct RaftMachine {
    node: RaftNode,
    staged: Staged,
    /// The last index queued to apply, at or past the node's `last_applied`.
    applying: LogIndex,
}

pub(crate) struct RaftRuntime {
    /// The range whose Raft group this runtime drives.
    range: RangeId,
    config: NodeConfig,
    member: MemberId,
    /// The incarnation whose state this boot retired, until this member is a voter.
    stale: Option<u32>,
    /// Why this rejoining boot is not yet a member, reported as its mode.
    quorum_lost: StdMutex<Option<String>>,
    machine: Mutex<RaftMachine>,
    /// Written only by the job task, so records reach the disk in the order steps staged them.
    wal: Arc<StdMutex<RaftWal>>,
    /// Steps whose records wait for the log writer. Shutdown drains what the writer left.
    jobs: StdMutex<VecDeque<Job>>,
    job_wake: Notify,
    applies: UnboundedSender<Applying>,
    pending_applies: StdMutex<Option<UnboundedReceiver<Applying>>>,
    /// The index of the snapshot on disk. Each write holds it on its blocking thread, so an older
    /// snapshot never replaces a newer one, even when the task that started the write is cancelled.
    snapshot_file: Arc<StdMutex<LogIndex>>,
    images: UnboundedSender<Image>,
    pending_images: StdMutex<Option<UnboundedReceiver<Image>>>,
    /// Set from handing the writer an image until its file lands, so one is written at a time.
    imaging: AtomicBool,
    state: Arc<RwLock<KvState>>,
    /// The client API of each slot, so a refusal can name the leader's.
    clients: StdRwLock<BTreeMap<Slot, SocketAddr>>,
    waiters: Arc<StdMutex<HashMap<LogIndex, PendingProposal>>>,
    queue: StdMutex<Vec<PendingProposal>>,
    flush: Notify,
    next_proposal_id: AtomicU64,
    /// Shared by every range on this node.
    transport: Arc<PeerTransport>,
    /// How long each proposal takes to return its result.
    proposals: Histogram,
    failed: AtomicBool,
    /// Names each snapshot receive's own file.
    next_rx: AtomicU64,
    /// Set by shutdown. Each loop stops waiting for work and returns, and none is dropped mid-step.
    stop: watch::Sender<bool>,
    /// Outcomes of snapshot transfers, which only Raft's report moves a follower past.
    snapshot_reports: StdMutex<Option<UnboundedReceiver<SnapshotReport>>>,
    /// Woken after every step, so reads and membership changes waiting on
    /// commit or a read-index round re-check without polling.
    progress: Notify,
}

impl RaftRuntime {
    /// Decide which member this boot is, open the WAL and the snapshot file,
    /// and load the snapshot into `state`. Nothing votes or acks before this returns.
    /// The Raft state stored for this range, which the node reads from every
    /// range to decide one boot for all of them.
    pub(crate) fn stored_state(config: &NodeConfig) -> Result<Persistent, RuntimeError> {
        validate_config(config)?;
        Ok(RaftStore::open(&config.raft_dir(), initial_state(config))?.persistent().clone())
    }

    pub(crate) async fn open(
        config: NodeConfig,
        state: Arc<RwLock<KvState>>,
        range: RangeId,
        transport: Arc<PeerTransport>,
        proposals: Histogram,
        boot: Boot,
    ) -> Result<Self, RuntimeError> {
        let mut store = RaftStore::open(&config.raft_dir(), initial_state(&config))?;
        let member = boot.member();
        info!(%member, %range, ?boot, "decided Raft member");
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
        crate::snapshot::remove_incoming(&config.snapshot_dir())?;
        if let Some((meta, mut restored)) = crate::snapshot::read(&config.snapshot_dir())? {
            restored.changes = Changes::new(config.store.watch_buffer);
            restore_snapshot(&mut persistent, meta)?;
            *state.write().await = restored;
        }
        let node = RaftNode::restore(consensus, persistent);
        let applying = node.last_applied();
        let on_disk = node.snapshot_meta().index;
        let (staged, wal) = store.split();
        let (applies, pending_applies) = unbounded_channel();
        let (images, pending_images) = unbounded_channel();
        let snapshot_reports = transport.register(range);
        // Addresses the log replicated override the configured ones.
        for (slot, addr) in config.peers.iter().chain(&state.read().await.peers) {
            transport.add(*slot, *addr);
        }
        let mut clients = config.client_peers.clone();
        clients.extend(&state.read().await.clients);
        Ok(Self {
            range,
            config,
            member,
            stale,
            quorum_lost: StdMutex::new(None),
            machine: Mutex::new(RaftMachine { node, staged, applying }),
            wal: Arc::new(StdMutex::new(wal)),
            jobs: StdMutex::new(VecDeque::new()),
            job_wake: Notify::new(),
            applies,
            pending_applies: StdMutex::new(Some(pending_applies)),
            snapshot_file: Arc::new(StdMutex::new(on_disk)),
            images,
            pending_images: StdMutex::new(Some(pending_images)),
            imaging: AtomicBool::new(false),
            state,
            clients: StdRwLock::new(clients),
            waiters: Arc::new(StdMutex::new(HashMap::new())),
            queue: StdMutex::new(Vec::new()),
            flush: Notify::new(),
            next_proposal_id: AtomicU64::new(1),
            transport,
            proposals,
            failed: AtomicBool::new(false),
            next_rx: AtomicU64::new(0),
            stop: watch::Sender::new(false),
            snapshot_reports: StdMutex::new(Some(snapshot_reports)),
            progress: Notify::new(),
        })
    }

    /// Drive the clock, the proposal flusher, the log writer, applier and snapshot writer, snapshot
    /// reports and any rejoin until one fails.
    pub(crate) async fn run(self: Arc<Self>) -> Result<(), RuntimeError> {
        tokio::try_join!(
            self.clone().tick_forever(),
            Box::pin(self.clone().write_log()),
            Box::pin(self.clone().apply_log()),
            Box::pin(self.clone().write_images()),
            self.clone().flush_proposals(),
            self.clone().report_snapshots(),
            async {
                tokio::select! {
                    rejoined = self.clone().rejoin() => rejoined,
                    () = self.stopped() => Ok(()),
                }
            }
        )?;
        Ok(())
    }

    async fn report_snapshots(self: Arc<Self>) -> Result<(), RuntimeError> {
        let mut reports = take_rx(&self.snapshot_reports)?;
        loop {
            let report = tokio::select! {
                report = reports.recv() => report,
                () = self.stopped() => None,
            };
            let Some((to, outcome)) = report else {
                return Ok(());
            };
            if self.failed() {
                return Err(RuntimeError::Failed);
            }
            self.machine.lock().await.node.report_snapshot(to, outcome);
        }
    }

    /// Ask every loop of this runtime to return once it holds no work.
    pub(crate) fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// Resolve once shutdown has called `stop`.
    async fn stopped(&self) {
        let mut stop = self.stop.subscribe();
        // The sender lives in `self`, so the wait ends only when the flag is set.
        let _ = stop.wait_for(|stop| *stop).await;
    }

    async fn tick_forever(self: Arc<Self>) -> Result<(), RuntimeError> {
        let mut next_tick = Instant::now() + TICK_INTERVAL;
        loop {
            tokio::select! {
                () = sleep_until(next_tick) => {}
                () = self.stopped() => return Ok(()),
            }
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
        if self.failed() {
            return Err(RuntimeError::Failed);
        }
        let mut machine = self.machine.lock().await;
        let was_leader = machine.node.is_leader();
        let effects = machine.node.step(message);
        self.dispatch(&mut machine, effects, was_leader).map_err(|error| self.fail(error))
    }

    /// Check a signed message from the peer at `sender`, its advertised Raft address.
    pub(crate) fn validate_message(
        &self,
        message: &Message,
        sender: SocketAddr,
    ) -> Result<(), MessageError> {
        if message.to != self.member.node() {
            return Err(MessageError::WrongRecipient {
                expected: self.member.node(),
                actual: message.to,
            });
        }
        if MemberId::from(message.from).slot() == self.config.slot {
            return Err(MessageError::SelfMessage);
        }
        // A sender the log has not routed yet, such as a leader that joined
        // while this node was down, is answered where it says it listens.
        // Raft, not the transport, decides whether to heed it.
        self.transport.route_reply(MemberId::from(message.from).slot(), sender);
        Ok(())
    }

    pub(crate) async fn configuration(&self) -> Configuration {
        self.machine.lock().await.node.configuration()
    }

    /// This range's leader, commit and applied indexes, read together.
    pub(crate) async fn progress(&self) -> Progress {
        let machine = self.machine.lock().await;
        let leader = machine.node.leader();
        Progress {
            leader_slot: leader.map(|leader| u64::from(MemberId::from(leader).slot().0)),
            is_leader: machine.node.is_leader(),
            commit: machine.node.commit_index(),
            applied: machine.node.last_applied(),
        }
    }

    /// The configured node id of this range's leader, or 0 when none is known.
    pub(crate) async fn leader_slot(&self) -> u64 {
        let leader = self.machine.lock().await.node.leader();
        leader.map_or(0, |leader| u64::from(MemberId::from(leader).slot().0))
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
        if self.failed() {
            return Err(RuntimeError::Failed);
        }
        let mut machine = self.machine.lock().await;
        let was_leader = machine.node.is_leader();
        let mut effects = Effects::none();
        for _ in 0..ticks {
            effects = effects.merge(machine.node.tick());
        }
        self.dispatch(&mut machine, effects, was_leader).map_err(|error| self.fail(error))
    }

    async fn apply_command(
        &self,
        index: LogIndex,
        command: Command,
        leading: bool,
    ) -> Result<(Command, Result<KvApplyResult, ConnectError>), RuntimeError> {
        let state = self.state.clone();
        // Decoding and applying a large entry takes tens of milliseconds, too long for an async worker.
        let (command, applied) = tokio::task::spawn_blocking(move || {
            let applied = apply_entry(&mut state.blocking_write(), index, &command);
            (command, applied)
        })
        .await
        .map_err(|_| RuntimeError::WorkerPanicked)?;
        let Applied { before, after, route, result } = applied;
        if leading {
            self.compact_history(before, after);
        }
        if let (Some((slot, raft_addr, client_addr)), Ok(_)) = (route, &result) {
            self.transport.add(slot, raft_addr);
            self.route_client(slot, client_addr);
        }
        Ok((command, result))
    }

    pub(crate) fn route_client(&self, slot: Slot, client_addr: SocketAddr) {
        match self.clients.write() {
            Ok(mut clients) => clients.insert(slot, client_addr),
            Err(_poisoned) => std::process::abort(),
        };
    }

    /// Refuse as a follower, naming the leader's slot and client API as a typed detail.
    pub(crate) fn not_leader(&self, leader_hint: Option<NodeId>) -> ConnectError {
        let slot = leader_hint.map(|leader| MemberId::from(leader).slot());
        let client_addr = match self.clients.read() {
            Ok(clients) => slot.and_then(|slot| clients.get(&slot).copied()),
            Err(_poisoned) => std::process::abort(),
        };
        let client_url = client_addr.map(|addr| format!("http://{addr}"));
        let message = match (slot, &client_url) {
            (Some(slot), Some(url)) => {
                format!("not leader of range {}; the leader is node {slot} at {url}", self.range)
            }
            (Some(slot), None) => {
                format!("not leader of range {}; the leader is node {slot}", self.range)
            }
            (None, _) => format!("not leader of range {}; no leader is known", self.range),
        };
        let detail = NotLeader {
            slot: slot.map_or(0, |slot| u64::from(slot.0)),
            client_url: client_url.unwrap_or_default(),
            range_id: self.range.0,
            ..Default::default()
        };
        let mut error_detail = ErrorDetail::from_message(NOT_LEADER_TYPE, &detail);
        error_detail.debug = serde_json::to_value(&detail).ok();
        ConnectError::failed_precondition(message).with_detail(error_detail)
    }

    pub(crate) fn client_auth(&self) -> &crate::token::ClientAuth {
        &self.config.auth
    }

    pub(crate) fn knows_peer(&self, id: NodeId) -> bool {
        self.transport.contains(id)
    }

    /// Whether an earlier error stopped this runtime.
    fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Stop answering peers as a crashed process would; open peer streams outlive aborted tasks.
    #[cfg(test)]
    pub(crate) fn crash(&self) {
        self.failed.store(true, Ordering::Release);
        self.transport.stop();
    }

    fn fail(&self, error: RuntimeError) -> RuntimeError {
        self.failed.store(true, Ordering::Release);
        error
    }
}

/// What applying one entry changed, for the runtime to act on.
struct Applied {
    before: LogIndex,
    after: LogIndex,
    route: Option<(Slot, SocketAddr, SocketAddr)>,
    result: Result<KvApplyResult, ConnectError>,
}

fn apply_entry(state: &mut KvState, index: LogIndex, command: &Command) -> Applied {
    let before = state.store.applied();
    let Ok(entry) = postcard::from_bytes::<KvEntry>(&command.0) else {
        let result = Err(ConnectError::internal("invalid Raft command payload"));
        return Applied { before, after: before, route: None, result };
    };
    let route = match &entry.command {
        KvCommand::SetPeer { slot, raft_addr, client_addr, .. } => {
            Some((*slot, *raft_addr, *client_addr))
        }
        _ => None,
    };
    let result = state.apply(index, entry);
    Applied { before, after: state.store.applied(), route, result }
}

/// A range's Raft state before its first write. A joining node starts with
/// no voters and learns its configuration from the leader's log.
fn initial_state(config: &NodeConfig) -> Persistent {
    let voters = if config.join {
        Vec::new()
    } else {
        config.peers.keys().map(|slot| MemberId::first(*slot).node()).collect()
    };
    RaftNode::new(config.consensus.clone(), &voters).persistent().clone()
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

fn runtime_connect_error(error: &RuntimeError) -> ConnectError {
    ConnectError::internal(format!("Raft runtime failed: {error}"))
}

#[cfg(test)]
mod tests;

/// Hand a loop its rx end for life. A second taker gets an error, never a wait.
fn take_rx<T>(slot: &StdMutex<Option<T>>) -> Result<T, RuntimeError> {
    lock_std(slot).take().ok_or(RuntimeError::AlreadyRunning)
}
