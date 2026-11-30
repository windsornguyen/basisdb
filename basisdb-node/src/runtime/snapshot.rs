//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Taking and installing state-machine snapshots (dissertation chapter 5).

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use dedalus_raft::raft::{Message, Persistent};
use dedalus_raft::{NodeId, SnapshotMeta};
use tokio::sync::oneshot;

use super::inputs::Input;
use super::{RaftRuntime, RuntimeError};
use crate::auth::RaftSigner;
use crate::config::StoreConfig;
use crate::snapshot;

impl RaftRuntime {
    /// Decode the received file and hand it to the Ready loop with the request. Raft decides
    /// whether to install it (Figure 5.3 step 8: reset the state machine from the snapshot).
    pub(crate) async fn install_snapshot(
        &self,
        message: Message,
        incoming: snapshot::Incoming,
    ) -> Result<(), RuntimeError> {
        if self.failed() {
            return Err(RuntimeError::Failed);
        }
        let path = incoming.path().to_path_buf();
        // Decoding a whole state is long blocking work, and the receive holds the file until then.
        let (_, restored) = tokio::task::spawn_blocking(move || snapshot::read_file(&path))
            .await
            .map_err(|_| RuntimeError::WorkerPanicked)??;
        drop(incoming);
        let (reply, answer) = oneshot::channel();
        self.send(Input::Install(message, Box::new(restored), reply))?;
        match answer.await {
            Ok(Ok(())) => Ok(()),
            _ => Err(RuntimeError::Failed),
        }
    }

    /// A file for one snapshot receive.
    pub(crate) fn incoming(&self, dir: &std::path::Path) -> snapshot::Incoming {
        snapshot::Incoming::new(dir, self.next_rx.fetch_add(1, Ordering::Relaxed))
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
