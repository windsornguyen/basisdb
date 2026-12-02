//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The durable sorted-run state at a Raft checkpoint.

use std::sync::Arc;

use basisdb_storage::{Engine, EngineOptions};
use dedalus_raft::SnapshotMeta;
use dedalus_raft::raft::Persistent;
use object_store::local::LocalFileSystem;
use object_store::path::Path;

use super::{RuntimeError, restore_snapshot};
use crate::command::KvState;
use crate::config::NodeConfig;
use crate::incarnation::MemberId;
use crate::range::RangeId;
use crate::snapshot::{self, Image, SnapshotError};
use crate::store::sync_dir;

pub(super) const FLUSH_BYTES: u64 = 4 << 20;

pub(super) struct RunStore {
    pub(super) engine: Engine,
    pub(super) shared: Path,
}

impl RunStore {
    pub(super) async fn open(
        config: &NodeConfig,
        range: RangeId,
        member: MemberId,
    ) -> Result<Option<Self>, RuntimeError> {
        let Some(dir) = &config.run_store_dir else { return Ok(None) };
        let dir = std::path::absolute(dir).map_err(SnapshotError::Io)?;
        fs_err::create_dir_all(&dir).map_err(SnapshotError::Io)?;
        let store = LocalFileSystem::new_with_prefix(&dir)
            .map_err(RuntimeError::RunObjects)?
            .with_fsync(true);
        let root = Path::from("ranges").join(range.to_string());
        let private = root.clone().join("replicas").join(member.node().0.to_string());
        let options = EngineOptions { cache_bytes: 8 << 20, ..EngineOptions::default() };
        let store: Arc<dyn object_store::ObjectStore> = Arc::new(store);
        let store = if let Some(key) = &config.encryption {
            Arc::new(basisdb_storage::encryption::EncryptedStore::new(store, key.clone()))
                as Arc<dyn object_store::ObjectStore>
        } else {
            store
        };
        let engine = Engine::open(store, private, options).await?;
        Ok(Some(Self { engine, shared: root.join("shared") }))
    }

    pub(super) async fn recover(
        &mut self,
        config: &NodeConfig,
        persistent: &mut Persistent,
        saved: Option<(SnapshotMeta, KvState)>,
    ) -> Result<Option<KvState>, RuntimeError> {
        let local = self.checkpoint()?;
        let mut latest = local;
        let mut saved_index = 0;
        if let Some((meta, marker)) = saved {
            let digest = marker.snapshot_runs.ok_or(SnapshotError::StoreMismatch)?;
            saved_index = meta.index;
            if latest.as_ref().is_some_and(|(local, _)| local.index == meta.index && local != &meta)
            {
                return Err(RuntimeError::MissingRunCheckpoint);
            }
            if latest.as_ref().is_none_or(|(local, _)| local.index < meta.index) {
                latest = Some((meta.clone(), self.restore(&meta, digest).await?));
            }
        }
        let Some((meta, state)) = latest else {
            if persistent.log.snapshot_index() != 0 {
                return Err(RuntimeError::MissingRunCheckpoint);
            }
            return Ok(None);
        };
        if meta.index > saved_index {
            if meta.index > persistent.log.last_index()
                || persistent.log.term_at(meta.index) != meta.term
            {
                return Err(RuntimeError::MissingRunCheckpoint);
            }
            let digest = self.engine.capture_checkpoint()?.publish(&self.shared).await?;
            let dir = config.snapshot_dir();
            let temp = snapshot::write_temp(
                &dir,
                &Image::reference(meta.clone(), digest),
                config.encryption.as_ref(),
            )?;
            snapshot::place(&dir, &temp)?;
            sync_dir(&dir).map_err(SnapshotError::Io)?;
        }
        restore_snapshot(persistent, meta)?;
        if !config.retention.is_empty() {
            installed(self.engine.reclaim_covered_runs().await)?;
        }
        self.engine.sweep().await?;
        Ok(Some(state))
    }

    fn checkpoint(&self) -> Result<Option<(SnapshotMeta, KvState)>, RuntimeError> {
        let payload = &self.engine.manifest().checkpoint;
        if payload.is_empty() {
            if self.engine.manifest().sequence == 0 {
                return Ok(None);
            }
            return Err(RuntimeError::MissingRunCheckpoint);
        }
        let (meta, mut state): (SnapshotMeta, KvState) =
            postcard::from_bytes(payload).map_err(RuntimeError::RunCheckpointCodec)?;
        if state.applied > meta.index || self.engine.manifest().applied > state.applied {
            return Err(RuntimeError::MissingRunCheckpoint);
        }
        state.runs = Some(self.engine.reader().clone());
        Ok(Some((meta, state)))
    }

    pub(super) async fn restore(
        &mut self,
        expected: &SnapshotMeta,
        digest: [u8; 32],
    ) -> Result<KvState, RuntimeError> {
        installed(self.engine.restore_checkpoint(&self.shared, digest).await)?;
        let (meta, state) = self.checkpoint()?.ok_or(RuntimeError::MissingRunCheckpoint)?;
        if &meta != expected {
            return Err(RuntimeError::MissingRunCheckpoint);
        }
        Ok(state)
    }
}

pub(super) fn installed(result: Result<(), basisdb_storage::Error>) -> Result<(), RuntimeError> {
    match result {
        Ok(()) => Ok(()),
        Err(error @ basisdb_storage::Error::PruneFailed { .. }) => {
            tracing::warn!(%error, "sorted-run checkpoint is durable");
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}
