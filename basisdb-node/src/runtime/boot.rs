//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Opening a range: the member this boot is, its WAL and its snapshot file, parked until the
//! threads take them.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

use dedalus_raft::raft::Persistent;
use dedalus_raft::{RaftNode, SnapshotMeta};
use fs_err as fs;
use prometheus_client::metrics::histogram::Histogram;
use tokio::sync::{RwLock, watch};
use tracing::{info, warn};

use super::snapshot::SnapshotFile;
use super::{Input, RaftRuntime, RuntimeError, Shared, Status};
use crate::command::KvState;
use crate::config::{NodeConfig, STALE_PREFIX};
use crate::incarnation::{Boot, MemberId};
use crate::range::RangeId;
use crate::store::{RaftStore, RaftWal, Staged, sync_dir};
use crate::transport::PeerTransport;
use crate::watch::Changes;

/// What the threads take when the runtime starts.
pub(super) struct Parked {
    pub(super) runs: Option<super::runs::RunStore>,
    pub(super) node: RaftNode,
    pub(super) staged: Staged,
    pub(super) wal: RaftWal,
    pub(super) inputs: Receiver<Input>,
}

impl RaftRuntime {
    #[cfg(test)]
    pub(crate) fn install_wal_faults(&self) -> Option<mpsc::Sender<crate::store::WalFault>> {
        super::lock_std(&self.parked).as_mut().map(|parked| parked.wal.install_faults())
    }

    /// The Raft state stored for this range, which the node reads from every
    /// range to decide one boot for all of them.
    pub(crate) fn stored_state(config: &NodeConfig) -> Result<Persistent, RuntimeError> {
        config.validate()?;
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
        let gc = config.run_store_dir.as_ref().map(|root| {
            super::snapshot_gc::SnapshotGc::new(
                root.join("ranges").join(range.to_string()).join("shared"),
                member.node().0.to_string(),
            )
        });
        let _snapshot_hold = super::snapshot_gc::SnapshotGc::acquire(gc.clone()).await?;
        crate::snapshot::remove_incoming(&config.snapshot_dir())?;
        let saved = crate::snapshot::read(&config.snapshot_dir())?;
        let mut runs = super::runs::RunStore::open(&config, range, member).await?;
        let restored = if let Some(runs) = &mut runs {
            let mut restored =
                runs.recover(&config, &mut persistent, saved).await?.unwrap_or_else(KvState::new);
            restored.runs = Some(runs.engine.reader().clone());
            Some(restored)
        } else if let Some((meta, restored)) = saved {
            if restored.snapshot_runs.is_some() {
                return Err(crate::snapshot::SnapshotError::StoreMismatch.into());
            }
            restore_snapshot(&mut persistent, meta)?;
            Some(restored)
        } else {
            None
        };
        if let Some(mut restored) = restored {
            restored.changes = Changes::new(config.store.watch_buffer);
            *state.write().await = restored;
        }
        let node = RaftNode::restore(consensus, persistent);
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
        let mut snapshot = SnapshotFile::new(config.snapshot_dir(), node.snapshot_meta().index);
        snapshot.gc = gc;
        if let Some(gc) = &snapshot.gc {
            let _hold = gc.hold()?;
            if let Some(digest) = super::snapshot_gc::SnapshotGc::digest(
                &crate::snapshot::current_path(&snapshot.dir),
            )? {
                gc.protect(None, digest)?;
            }
        }
        let (staged, wal) = store.split();
        Ok(Self {
            config,
            member,
            stale,
            quorum_lost: StdMutex::new(None),
            shared,
            state,
            inputs,
            parked: StdMutex::new(Some(Parked { node, staged, wal, inputs: receiver, runs })),
            snapshot: Arc::new(snapshot),
            proposals,
            next_rx: AtomicU64::new(0),
        })
    }
}

/// Open the WAL, retiring the old state first on a rejoining boot.
fn open_store(
    config: &NodeConfig,
    consensus: &dedalus_raft::ConsensusConfig,
    boot: &Boot,
) -> Result<(RaftStore, Option<u32>), RuntimeError> {
    if let Boot::Rejoin { stale, .. } = boot {
        retire(config, *stale)?;
        let empty = RaftNode::new(consensus.clone(), &[]);
        return Ok((
            RaftStore::open(&config.raft_dir(), empty.persistent().clone())?,
            Some(*stale),
        ));
    }

    // A clean shutdown proves the disk is current. The retired directory
    // stays until this range has applied its admission as a voter.
    let pending = if let Boot::Resume(member) = boot
        && member.incarnation() > 1
    {
        let stale = member.incarnation() - 1;
        let dir = config.stale_dir(stale);
        dir.try_exists()
            .map_err(|source| RuntimeError::PendingAdmission { dir, source })?
            .then_some(stale)
    } else {
        None
    };
    Ok((RaftStore::open(&config.raft_dir(), initial_state(config))?, pending))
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

/// Bring the log up to a snapshot file written before a crash kept the WAL from following.
pub(crate) fn restore_snapshot(
    persistent: &mut Persistent,
    meta: SnapshotMeta,
) -> Result<(), RuntimeError> {
    let log = persistent.log.snapshot_index();
    if meta.index < log {
        return Err(RuntimeError::SnapshotBehindLog { snapshot: meta.index, log });
    }
    if meta.index > log {
        persistent.log.install_snapshot(meta.index, meta.term, meta.configuration);
    }
    Ok(())
}

/// Move the state an unproven boot found into `stale-<incarnation>`, never to be opened as Raft state.
fn retire(config: &NodeConfig, incarnation: u32) -> Result<(), RuntimeError> {
    let dir = config.stale_dir(incarnation);
    let moved = || -> io::Result<()> {
        fs::create_dir(&dir)?;
        for current in [config.raft_dir(), config.snapshot_dir()] {
            if let Some(name) = current.file_name().filter(|_| current.exists()) {
                fs::rename(&current, dir.join(name))?;
            }
        }
        sync_dir(&dir)?;
        sync_dir(Path::new(config.storage.data_dir.as_str()))
    };
    moved().map_err(|source| RuntimeError::Retire { dir: dir.clone(), source })?;
    warn!(dir = %dir.display(), "kept unproven Raft state aside");
    Ok(())
}

/// Delete every retired state once this member votes again.
pub(super) fn remove_stale(config: &NodeConfig) -> io::Result<()> {
    let data_dir = Path::new(config.storage.data_dir.as_str());
    for entry in fs::read_dir(data_dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(STALE_PREFIX) {
            fs::remove_dir_all(entry.path())?;
        }
    }
    sync_dir(data_dir)
}
