//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A range replica's runtime: a Ready loop that owns the Raft state machine, a WAL writer, an
//! applier that owns the key-value state and an image writer, each on its own thread and joined
//! only by channels (`spec/15-range-runtime.md`). `RaftRuntime` holds the loop's input channel
//! and the watches it publishes, and every request is a send onto the loop.

mod apply;
mod boot;
mod calls;
mod identity;
mod inputs;
mod io;
mod ready;
mod retention;
mod runs;
mod snapshot;
pub(crate) mod snapshot_gc;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

use dedalus_raft::LogIndex;
use dedalus_raft::raft::Persistent;
use prometheus_client::metrics::histogram::Histogram;
use thiserror::Error;
use tokio::sync::{RwLock, watch};

use crate::command::KvState;
use crate::config::{ConfigError, NodeConfig};
use crate::incarnation::{IncarnationError, MemberId, Slot};
use crate::metrics::Progress;
use crate::range::RangeId;
use crate::snapshot::SnapshotError;
use crate::store::StoreError;
use crate::transport::PeerTransport;
pub(crate) use boot::restore_snapshot;
pub(crate) use identity::lock_std;
pub(crate) use inputs::Input;
pub(crate) use ready::Status;
#[cfg(test)]
pub(crate) use {
    apply::answer,
    inputs::{Received, Refusal},
    ready::{Applying, Io, Ready},
};

#[derive(Debug, Error)]
pub(crate) enum RuntimeError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error("applying a committed command to the store failed")]
    ApplyStorage(#[source] connectrpc::ConnectError),
    #[error(transparent)]
    RunStorage(#[from] basisdb_storage::Error),
    #[error("opening the shared run object store failed")]
    RunObjects(#[source] object_store::Error),
    #[error("encoding or decoding the run checkpoint state failed")]
    RunCheckpointCodec(#[source] postcard::Error),
    #[error("the durable run checkpoint does not cover the expected Raft position")]
    MissingRunCheckpoint,
    #[error("the store cannot pin its watermark for a snapshot")]
    Pin(#[from] basisdb_mvcc::VersionError),
    #[error(transparent)]
    Incarnation(#[from] IncarnationError),
    #[error("moving unproven Raft state to {dir} failed")]
    Retire { dir: PathBuf, source: std::io::Error },
    #[error("checking for pending admission at {dir} failed")]
    PendingAdmission { dir: PathBuf, source: std::io::Error },
    #[error("snapshot at index {snapshot} is behind the Raft log's snapshot at index {log}")]
    SnapshotBehindLog { snapshot: LogIndex, log: LogIndex },
    #[error("Raft runtime previously failed")]
    Failed,
    #[error("a Raft runtime thread panicked")]
    WorkerPanicked,
    #[error("starting a Raft runtime thread failed")]
    Spawn(#[source] std::io::Error),
    #[error("this range's runtime is already running")]
    AlreadyRunning,
}

/// What every thread of the runtime reads.
pub(crate) struct Shared {
    range: RangeId,
    transport: Arc<PeerTransport>,
    /// The client API of each slot, so a refusal can name the leader's.
    clients: StdRwLock<BTreeMap<Slot, SocketAddr>>,
    failed: AtomicBool,
    status: watch::Sender<Status>,
    /// Set once every runtime thread has ended, however it ended.
    ended: watch::Sender<bool>,
    /// The durable Raft state the Ready loop left when it stopped cleanly.
    stopped: StdMutex<Option<Persistent>>,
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
    parked: StdMutex<Option<boot::Parked>>,
    snapshot: Arc<snapshot::SnapshotFile>,
    /// How long each proposal takes to return its result.
    proposals: Histogram,
    /// Names each snapshot receive's own file.
    next_rx: AtomicU64,
}

impl RaftRuntime {
    /// What the Ready loop published after its last turn.
    pub(crate) fn status(&self) -> watch::Receiver<Status> {
        self.shared.status.subscribe()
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

    pub(crate) fn mode(&self) -> String {
        let quorum_lost = lock_std(&self.quorum_lost).clone();
        quorum_lost.unwrap_or_else(|| self.shared.status.borrow().role.to_owned())
    }

    pub(crate) fn config(&self) -> &NodeConfig {
        &self.config
    }

    pub(crate) fn member(&self) -> MemberId {
        self.member
    }

    fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire)
    }
}
