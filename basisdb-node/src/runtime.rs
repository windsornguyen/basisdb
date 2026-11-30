//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A range replica's runtime: a Ready loop that owns the Raft state machine and the WAL, an
//! applier that owns the key-value state and an image writer that owns the snapshot file, each on
//! its own thread and joined only by channels (`spec/15-range-runtime.md`).

mod apply;
mod identity;
mod inputs;
mod io;
mod propose;
mod read;
mod ready;
mod snapshot;

use std::collections::{BTreeMap, HashSet};
use std::io as stdio;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

use connectrpc::ConnectError;
use dedalus_raft::raft::{Message, Persistent};
use dedalus_raft::{Command, CompactError, Configuration, LogIndex, NodeId, RaftNode};
use prometheus_client::metrics::histogram::Histogram;
use thiserror::Error;
use tokio::sync::{RwLock, oneshot, watch};
use tokio::time::Duration;
use tracing::info;

use crate::command::{KvApplyResult, KvCommand, KvEntry, KvState};
use crate::config::NodeConfig;
use crate::incarnation::{Boot, IncarnationError, MemberId, Slot};
use crate::metrics::Progress;
use crate::range::RangeId;
use crate::snapshot::SnapshotError;
use crate::store::{RaftStore, RaftWal, Staged, StoreError};
use crate::transport::PeerTransport;
use crate::watch::Changes;
pub(crate) use identity::lock_std;
use identity::retire;
pub(crate) use inputs::Input;
pub(crate) use snapshot::restore_snapshot;

const TICK_INTERVAL: Duration = Duration::from_millis(1);
const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub(crate) enum RuntimeError {
    #[error("cluster peers do not map slot {slot} to its Raft address {raft_addr}")]
    InvalidSelfPeer { slot: Slot, raft_addr: SocketAddr },
    #[error("cluster peers contain duplicate Raft address {address}")]
    DuplicatePeerAddress { address: SocketAddr },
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
        source: stdio::Error,
    },
    #[error("snapshot at index {snapshot} is behind the Raft log's snapshot at index {log}")]
    SnapshotBehindLog { snapshot: LogIndex, log: LogIndex },
    #[error("Raft runtime previously failed")]
    Failed,
    #[error("a Raft runtime thread panicked")]
    WorkerPanicked,
    #[error("starting a Raft runtime thread failed")]
    Spawn(#[source] stdio::Error),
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

/// What the Ready loop publishes after every turn, for queries and waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) leader: Option<NodeId>,
    pub(crate) role: &'static str,
    pub(crate) term: dedalus_raft::Term,
    pub(crate) commit: LogIndex,
    pub(crate) applied: LogIndex,
    pub(crate) last_index: LogIndex,
    pub(crate) configuration: Configuration,
}

impl Status {
    fn of(node: &RaftNode) -> Self {
        let role = if node.is_leader() {
            "leader"
        } else if node.is_candidate() {
            "candidate"
        } else if node.is_precandidate() {
            "precandidate"
        } else {
            "follower"
        };
        Self {
            leader: node.leader(),
            role,
            term: node.term(),
            commit: node.commit_index(),
            applied: node.last_applied(),
            last_index: node.persistent().log.last_index(),
            configuration: node.configuration(),
        }
    }
}

/// What every thread of the runtime reads.
pub(crate) struct Shared {
    range: RangeId,
    transport: Arc<PeerTransport>,
    /// The client API of each slot, so a refusal can name the leader's.
    clients: StdRwLock<BTreeMap<Slot, SocketAddr>>,
    failed: AtomicBool,
    status: watch::Sender<Status>,
    /// Set once the Ready loop has ended, however it ended.
    ended: watch::Sender<bool>,
    /// The durable Raft state the Ready loop left when it stopped cleanly.
    stopped: StdMutex<Option<Persistent>>,
}

impl Shared {
    fn route_client(&self, slot: Slot, client_addr: SocketAddr) {
        match self.clients.write() {
            Ok(mut clients) => clients.insert(slot, client_addr),
            Err(_poisoned) => std::process::abort(),
        };
    }
}

/// The parts the threads take when the runtime starts.
struct Parked {
    node: RaftNode,
    staged: Staged,
    wal: RaftWal,
    inputs: Receiver<Input>,
}

pub(crate) struct RaftRuntime {
    config: NodeConfig,
    member: MemberId,
    /// The incarnation whose state this boot retired, until this member is a voter.
    stale: Option<u32>,
    /// Why this rejoining boot is not yet a member, reported as its mode.
    quorum_lost: StdMutex<Option<String>>,
    shared: Arc<Shared>,
    state: Arc<RwLock<KvState>>,
    inputs: Sender<Input>,
    parked: StdMutex<Option<Parked>>,
    /// The index of the snapshot on disk, held while a snapshot file is written.
    on_disk: Arc<StdMutex<LogIndex>>,
    /// The newest snapshot taken or installed when the runtime opened.
    snapshotted: LogIndex,
    /// How long each proposal takes to return its result.
    proposals: Histogram,
    /// Names each snapshot receive's own file.
    next_rx: AtomicU64,
}

impl RaftRuntime {
    /// The Raft state stored for this range, which the node reads from every
    /// range to decide one boot for all of them.
    pub(crate) fn stored_state(config: &NodeConfig) -> Result<Persistent, RuntimeError> {
        validate_config(config)?;
        Ok(RaftStore::open(&config.raft_dir(), initial_state(config))?.persistent().clone())
    }

    /// Decide which member this boot is, open the WAL and the snapshot file,
    /// and load the snapshot into `state`. Nothing votes or acks before this returns.
    pub(crate) async fn open(
        config: NodeConfig,
        state: Arc<RwLock<KvState>>,
        range: RangeId,
        transport: Arc<PeerTransport>,
        proposals: Histogram,
        boot: Boot,
    ) -> Result<Self, RuntimeError> {
        let member = boot.member();
        info!(%member, %range, ?boot, "decided Raft member");
        let mut consensus = config.consensus.clone();
        consensus.id = member.node();
        let (store, stale) = open_store(&config, &consensus, &boot)?;
        let mut persistent = store.persistent().clone();
        crate::snapshot::remove_incoming(&config.snapshot_dir())?;
        if let Some((meta, mut restored)) = crate::snapshot::read(&config.snapshot_dir())? {
            restored.changes = Changes::new(config.store.watch_buffer);
            restore_snapshot(&mut persistent, meta)?;
            *state.write().await = restored;
        }
        let node = RaftNode::restore(consensus, persistent);
        let snapshotted = node.snapshot_meta().index;
        let (staged, wal) = store.split();
        let (inputs, receiver) = mpsc::channel();
        let reports = inputs.clone();
        transport.register(
            range,
            Box::new(move |(to, outcome)| {
                let _ = reports.send(Input::SnapshotReport(to, outcome));
            }),
        );
        // Addresses the log replicated override the configured ones.
        for (slot, addr) in config.peers.iter().chain(&state.read().await.peers) {
            transport.add(*slot, *addr);
        }
        let mut clients = config.client_peers.clone();
        clients.extend(&state.read().await.clients);
        let shared = Arc::new(Shared {
            range,
            transport,
            clients: StdRwLock::new(clients),
            failed: AtomicBool::new(false),
            status: watch::Sender::new(Status::of(&node)),
            ended: watch::Sender::new(false),
            stopped: StdMutex::new(None),
        });
        Ok(Self {
            config,
            member,
            stale,
            quorum_lost: StdMutex::new(None),
            shared,
            state,
            inputs,
            parked: StdMutex::new(Some(Parked { node, staged, wal, inputs: receiver })),
            on_disk: Arc::new(StdMutex::new(snapshotted)),
            snapshotted,
            proposals,
            next_rx: AtomicU64::new(0),
        })
    }

    /// Run the Ready loop, the applier and the image writer, and any rejoin, until one fails or
    /// shutdown stops them.
    pub(crate) async fn run(self: Arc<Self>) -> Result<(), RuntimeError> {
        let parked = lock_std(&self.parked).take().ok_or(RuntimeError::AlreadyRunning)?;
        let threads = io::start(&self, parked)?;
        // A driver dropped mid-run still stops the threads, after the turn in progress.
        let _halt = Halt(self.clone());
        let mut ended = self.shared.ended.subscribe();
        let rejoin = async {
            tokio::select! {
                rejoined = self.clone().rejoin() => rejoined,
                _ = ended.wait_for(|ended| *ended) => Ok(()),
            }
        };
        let (finished, rejoined) = tokio::join!(threads.join(), rejoin);
        finished?;
        rejoined
    }

    /// Ask the Ready loop to finish its turn and stop. The applier drains after it.
    pub(crate) fn stop(&self) {
        let _ = self.inputs.send(Input::Stop);
    }

    pub(crate) fn step(&self, message: Message) -> Result<(), RuntimeError> {
        self.send(Input::Message(message))
    }

    fn send(&self, input: Input) -> Result<(), RuntimeError> {
        if self.failed() {
            return Err(RuntimeError::Failed);
        }
        self.inputs.send(input).map_err(|_| RuntimeError::Failed)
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
        self.shared.transport.route_reply(MemberId::from(message.from).slot(), sender);
        Ok(())
    }

    /// What the Ready loop published after its last turn.
    /// Resolve once the Ready loop and the threads it owns have let go of the WAL, or at
    /// once if the loop never ran.
    pub(crate) async fn ended(&self) {
        if lock_std(&self.parked).is_some() {
            return;
        }
        let mut ended = self.shared.ended.subscribe();
        let _ = ended.wait_for(|ended| *ended).await;
    }

    pub(crate) fn status(&self) -> watch::Receiver<Status> {
        self.shared.status.subscribe()
    }

    pub(crate) fn configuration(&self) -> Configuration {
        self.shared.status.borrow().configuration.clone()
    }

    /// This range's leader, commit and applied indexes, read together.
    pub(crate) fn progress(&self) -> Progress {
        let status = self.shared.status.borrow();
        Progress {
            leader_slot: status.leader.map(|leader| u64::from(MemberId::from(leader).slot().0)),
            is_leader: status.role == "leader",
            commit: status.commit,
            applied: status.applied,
        }
    }

    /// The configured node id of this range's leader, or 0 when none is known.
    pub(crate) fn leader_slot(&self) -> u64 {
        let leader = self.shared.status.borrow().leader;
        leader.map_or(0, |leader| u64::from(MemberId::from(leader).slot().0))
    }

    pub(crate) fn mode(&self) -> String {
        if let Some(quorum_lost) = lock_std(&self.quorum_lost).clone() {
            return quorum_lost;
        }
        self.shared.status.borrow().role.to_owned()
    }

    pub(crate) fn client_auth(&self) -> &crate::token::ClientAuth {
        &self.config.auth
    }

    pub(crate) fn knows_peer(&self, id: NodeId) -> bool {
        self.shared.transport.contains(id)
    }

    /// Whether an earlier error stopped this runtime.
    fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire)
    }

    /// Stop answering peers as a crashed process would. The Ready loop ends at its next turn
    /// without persisting, and open peer streams outlive the runtime.
    #[cfg(test)]
    pub(crate) fn crash(&self) {
        self.shared.failed.store(true, Ordering::Release);
        self.shared.transport.stop();
        let _ = self.inputs.send(Input::Applied(0));
    }
}

/// Stops the threads when their driver is dropped before they end.
struct Halt(Arc<RaftRuntime>);

impl Drop for Halt {
    fn drop(&mut self) {
        if !*self.0.shared.ended.borrow() {
            self.0.stop();
        }
    }
}

/// Open the WAL, retiring the old state first on a rejoining boot.
fn open_store(
    config: &NodeConfig,
    consensus: &dedalus_raft::ConsensusConfig,
    boot: &Boot,
) -> Result<(RaftStore, Option<u32>), RuntimeError> {
    match boot {
        Boot::Fresh(_) | Boot::Resume(_) => {
            Ok((RaftStore::open(&config.raft_dir(), initial_state(config))?, None))
        }
        Boot::Rejoin { stale, .. } => {
            retire(config, *stale)?;
            let empty = RaftNode::new(consensus.clone(), &[]);
            Ok((RaftStore::open(&config.raft_dir(), empty.persistent().clone())?, Some(*stale)))
        }
    }
}

/// What applying one entry changed, for the applier to act on.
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

/// Encode a command as the log entry the leader stamps with its wall-clock time.
fn encode(command: KvCommand) -> Result<Command, ConnectError> {
    let entry = KvEntry { at_ms: propose::unix_time_ms()?, command };
    postcard::to_stdvec(&entry)
        .map(Command)
        .map_err(|_| ConnectError::internal("failed to encode Raft command"))
}

/// The loop's answer to one request.
type Answer<T> = oneshot::Receiver<Result<T, inputs::Refusal>>;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use inputs::Refusal;
#[cfg(test)]
pub(crate) use ready::{Applying, Io, Ready};
