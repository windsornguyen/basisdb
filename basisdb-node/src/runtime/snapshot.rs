//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Taking and installing state-machine snapshots (dissertation chapter 5).

use std::path::PathBuf;

use basisdb_raft::raft::{Effects, Message};
use basisdb_raft::{NodeId, RaftNode};
use tokio::sync::MutexGuard;
use tracing::info;

use super::{RaftRuntime, RuntimeError};
use crate::auth::RaftSigner;
use crate::command::KvState;
use crate::snapshot;

impl RaftRuntime {
    // The file lands before the compacted log is saved, so on restart it never trails the WAL.
    pub(super) async fn take_snapshot_if_due(
        &self,
        node: &mut RaftNode,
    ) -> Result<Option<Effects>, RuntimeError> {
        let applied = node.last_applied();
        if applied.saturating_sub(node.snapshot_meta().index) < self.config.snapshot_entries {
            return Ok(None);
        }
        let effects = node.compact(applied)?;
        let state = self.state.read().await;
        snapshot::write(&self.config.snapshot_dir(), &node.snapshot_meta(), &state)?;
        Ok(Some(effects))
    }

    /// Step the request for `snapshot/incoming` and swap the state in if Raft accepts it.
    pub(crate) async fn install_snapshot(
        &self,
        message: Message,
        restored: KvState,
    ) -> Result<(), RuntimeError> {
        self.ensure_healthy()?;
        let mut machine = self.machine.lock().await;
        let was_leader = machine.node.is_leader();
        let mut effects = machine.node.step(message);
        let installed = async {
            if let Some(meta) = effects.install_snapshot.take() {
                snapshot::install_incoming(&self.config.snapshot_dir())?;
                info!(index = meta.index, term = meta.term, "installed Raft snapshot");
                for (id, addr) in &restored.peers {
                    self.transport.add(*id, *addr);
                }
                *self.state.write().await = restored;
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

    pub(crate) fn node_id(&self) -> NodeId {
        self.config.node_id
    }

    pub(crate) fn signer(&self) -> Option<RaftSigner> {
        self.config.raft_key.signer()
    }
}
