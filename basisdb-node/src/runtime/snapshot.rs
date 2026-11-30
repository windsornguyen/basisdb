//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Taking and installing state-machine snapshots (dissertation chapter 5).

use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::Ordering;

use dedalus_raft::raft::{Message, Persistent};
use dedalus_raft::{LogIndex, NodeId, SnapshotMeta};
use tokio::sync::oneshot;

use super::identity::lock_std;
use super::inputs::{Input, Received};
use super::{RaftRuntime, RuntimeError};
use crate::auth::RaftSigner;
use crate::config::StoreConfig;
use crate::snapshot;
use crate::store::sync_dir;

/// The snapshot file and the index it covers. The image writer and the Ready loop both put
/// files in place, and the lock is held only for the rename, so an older image never replaces
/// a newer snapshot.
pub(super) struct SnapshotFile {
    pub(super) dir: PathBuf,
    index: StdMutex<LogIndex>,
}

impl SnapshotFile {
    pub(super) fn new(dir: PathBuf, index: LogIndex) -> Self {
        Self { dir, index: StdMutex::new(index) }
    }

    /// Rename the synced snapshot `file` through `index` into place unless a newer one is
    /// there, then sync the directory so the rename survives a crash.
    pub(super) fn place(&self, file: &Path, index: LogIndex) -> Result<(), RuntimeError> {
        {
            let mut current = lock_std(&self.index);
            if *current >= index {
                return Ok(());
            }
            snapshot::place(&self.dir, file)?;
            *current = index;
        }
        sync_dir(&self.dir).map_err(snapshot::SnapshotError::Io)?;
        Ok(())
    }
}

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
        let (_, state) = tokio::task::spawn_blocking(move || snapshot::read_file(&path))
            .await
            .map_err(|_| RuntimeError::WorkerPanicked)??;
        let (reply, answer) = oneshot::channel();
        self.send(Input::Install(Box::new(Received { message, state, file: incoming }), reply))?;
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
