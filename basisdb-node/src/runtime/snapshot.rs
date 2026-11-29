//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Taking and installing state-machine snapshots (dissertation chapter 5).

use std::path::PathBuf;

use basisdb_raft::raft::{Effects, Message, Persistent};
use basisdb_raft::{NodeId, RaftNode, SnapshotMeta};
use tokio::sync::MutexGuard;
use tracing::info;

use super::{RaftRuntime, RuntimeError};
use crate::auth::RaftSigner;
use crate::config::StoreConfig;
use crate::snapshot;

impl RaftRuntime {
    // The file lands before the compacted log is saved, so on restart it never trails the WAL
    // (§5.1: store the restart state, then discard the log prefix).
    pub(super) async fn take_snapshot_if_due(
        &self,
        node: &mut RaftNode,
    ) -> Result<Option<Effects>, RuntimeError> {
        // §5.1.2: snapshot when the log reaches a fixed size, counted in entries.
        let applied = node.last_applied();
        if applied.saturating_sub(node.snapshot_meta().index) < self.config.snapshot_entries {
            return Ok(None);
        }
        let effects = node.compact(applied)?;
        let state = self.state.read().await;
        snapshot::write(&self.config.snapshot_dir(), &node.snapshot_meta(), &state)?;
        Ok(Some(effects))
    }

    /// Step the request for `snapshot/incoming`; decode and swap its state in only if Raft accepts it
    /// (Figure 5.3 step 8: reset the state machine from the snapshot).
    pub(crate) async fn install_snapshot(&self, message: Message) -> Result<(), RuntimeError> {
        self.ensure_healthy()?;
        let mut machine = self.machine.lock().await;
        let was_leader = machine.node.is_leader();
        let mut effects = machine.node.step(message);
        let installed = async {
            let dir = self.config.snapshot_dir();
            if let Some(meta) = effects.install_snapshot.take() {
                let (_, restored) = snapshot::read_file(&snapshot::incoming_path(&dir))?;
                snapshot::install_incoming(&dir)?;
                info!(index = meta.index, term = meta.term, "installed Raft snapshot");
                for (id, addr) in &restored.peers {
                    self.transport.add(*id, *addr);
                }
                for (slot, addr) in &restored.clients {
                    self.route_client(*slot, *addr);
                }
                *self.state.write().await = restored;
            } else {
                snapshot::remove_incoming(&dir)?;
            }
            self.handle_effects(&mut machine, effects, was_leader).await
        };
        installed.await.map_err(|error| self.fail(error))
    }

    /// Serialize receivers, which all stream into the same `incoming` file.
    pub(crate) async fn lock_incoming(&self) -> MutexGuard<'_, ()> {
        self.incoming.lock().await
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
