//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The snapshot file, and snapshots a peer sends (dissertation chapter 5).

use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::Ordering;

use dedalus_raft::LogIndex;
use dedalus_raft::raft::Message;

use super::identity::lock_std;
use super::inputs::{Input, Received};
use super::{RaftRuntime, RuntimeError};
use crate::snapshot;
use crate::store::sync_dir;

/// The snapshot file and the index it covers. The image writer and the Ready loop both put
/// files in place, and the lock is held only for the rename, so an older image never replaces
/// a newer snapshot.
pub(super) struct SnapshotFile {
    pub(super) dir: PathBuf,
    pub(super) key: Option<basisdb_crypto::ClusterKey>,
    pub(super) gc: Option<super::snapshot_gc::SnapshotGc>,
    index: StdMutex<LogIndex>,
}

impl SnapshotFile {
    pub(super) fn new(
        dir: PathBuf,
        index: LogIndex,
        key: Option<basisdb_crypto::ClusterKey>,
    ) -> Self {
        Self { dir, key, index: StdMutex::new(index), gc: None }
    }

    /// Rename the synced snapshot `file` through `index` into place unless a newer one is
    /// there, then sync the directory so the rename survives a crash.
    pub(super) fn place(&self, file: &Path, index: LogIndex) -> Result<(), RuntimeError> {
        {
            let mut current = lock_std(&self.index);
            if *current >= index {
                return Ok(());
            }
            let digest = if let Some(gc) = &self.gc {
                let digest = super::snapshot_gc::SnapshotGc::digest(file, self.key.as_ref())?
                    .ok_or(snapshot::SnapshotError::StoreMismatch)?;
                let previous = super::snapshot_gc::SnapshotGc::digest(
                    &snapshot::current_path(&self.dir),
                    self.key.as_ref(),
                )?;
                gc.protect(previous, digest)?;
                Some(digest)
            } else {
                None
            };
            snapshot::place(&self.dir, file)?;
            sync_dir(&self.dir).map_err(snapshot::SnapshotError::Io)?;
            if let (Some(gc), Some(digest)) = (&self.gc, digest) {
                gc.protect(None, digest)?;
            }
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
        let hold = super::snapshot_gc::SnapshotGc::acquire(self.snapshot.gc.clone()).await?;
        // Decoding a whole state is long blocking work, and the receive holds the file until then.
        let key = self.config.encryption.clone();
        let (_, mut state) =
            tokio::task::spawn_blocking(move || snapshot::read_file(&path, key.as_ref()))
                .await
                .map_err(|_| RuntimeError::WorkerPanicked)??;
        state.snapshot_hold = hold.map(std::sync::Arc::new);
        if state.snapshot_runs.is_some() != self.config.run_store_dir.is_some() {
            return Err(snapshot::SnapshotError::StoreMismatch.into());
        }
        self.send(Input::Install(Box::new(Received { message, state, file: incoming })))
    }

    /// A file for one snapshot receive.
    pub(crate) fn incoming(&self, dir: &Path) -> snapshot::Incoming {
        snapshot::Incoming::new(dir, self.next_rx.fetch_add(1, Ordering::Relaxed))
    }
}
