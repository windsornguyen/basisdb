//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Taking and installing state-machine snapshots (dissertation chapter 5).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use dedalus_raft::raft::{Message, Persistent};
use dedalus_raft::{NodeId, SnapshotMeta};
use tracing::info;

use super::{RaftRuntime, RuntimeError};
use crate::auth::RaftSigner;
use crate::config::StoreConfig;
use crate::snapshot;
use crate::watch::Changes;

impl RaftRuntime {
    /// Step the request for `snapshot/incoming`; decode and swap its state in only if Raft accepts it
    /// (Figure 5.3 step 8: reset the state machine from the snapshot).
    pub(crate) async fn install_snapshot(&self, message: Message) -> Result<(), RuntimeError> {
        self.ensure_healthy()?;
        let mut machine = self.machine.lock().await;
        let was_leader = machine.node.is_leader();
        let mut effects = machine.node.step(message);
        let installed = || {
            let dir = self.config.snapshot_dir();
            let install = match effects.install_snapshot.take() {
                Some(meta) => {
                    let (_, mut restored) = snapshot::read_file(&snapshot::incoming_path(&dir))?;
                    info!(index = meta.index, term = meta.term, "installed Raft snapshot");
                    for (id, addr) in &restored.peers {
                        self.transport.add(*id, *addr);
                    }
                    for (slot, addr) in &restored.clients {
                        self.route_client(*slot, *addr);
                    }
                    restored.changes = Changes::new(self.config.store.watch_buffer);
                    Some((meta, restored))
                }
                None => None,
            };
            // The job writes the state as the current file, after any compaction queued before it.
            snapshot::remove_incoming(&dir)?;
            self.dispatch_install(&mut machine, effects, was_leader, install)
        };
        installed().map_err(|error| self.fail(error))
    }

    /// Claim `snapshot/incoming`, or `None` while another rx streams into it. The sender retries
    /// after Raft's report, so rx never blocks.
    pub(crate) fn claim_rx(&self) -> Option<RxClaim<'_>> {
        let claimed =
            self.rx_busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire);
        claimed.ok().map(|_| RxClaim(&self.rx_busy))
    }

    pub(crate) fn snapshot_dir(&self) -> PathBuf {
        self.config.snapshot_dir()
    }

    pub(crate) fn tables_dir(&self) -> PathBuf {
        self.config.tables_dir()
    }

    pub(crate) fn store_config(&self) -> StoreConfig {
        self.config.store
    }

    pub(crate) fn node_id(&self) -> NodeId {
        self.member.node()
    }

    pub(crate) fn signer(&self) -> Option<RaftSigner> {
        self.config.raft_key.signer()
    }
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

/// Exclusive rx on `snapshot/incoming`, dropped when the stream ends or is cancelled.
pub(crate) struct RxClaim<'a>(&'a AtomicBool);

impl Drop for RxClaim<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
