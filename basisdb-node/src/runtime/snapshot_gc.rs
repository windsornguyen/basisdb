//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Filesystem-backed snapshot roots and a cross-process collection barrier.

use std::io;
use std::path::PathBuf;

use basisdb_crypto::{ClusterKey, Reader, Writer};
use basisdb_storage::RunCheckpoint;
use fs_err::File;
use std::io::Read;

use crate::snapshot::{self, SnapshotError};
use crate::store::sync_dir;

#[derive(Clone)]
pub(crate) struct SnapshotGc {
    directory: PathBuf,
    owner: String,
    key: Option<ClusterKey>,
}

impl SnapshotGc {
    pub(crate) async fn acquire(gc: Option<Self>) -> Result<Option<File>, SnapshotError> {
        tokio::task::spawn_blocking(move || gc.as_ref().map(Self::hold).transpose())
            .await
            .map_err(|error| SnapshotError::Io(io::Error::other(error)))?
    }

    pub(crate) fn new(directory: PathBuf, owner: String, key: Option<ClusterKey>) -> Self {
        Self { directory, owner, key }
    }

    pub(crate) fn hold(&self) -> Result<File, SnapshotError> {
        fs_err::create_dir_all(self.directory.join("roots"))?;
        let file = fs_err::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join("collection.lock"))?;
        file.file().lock_shared()?;
        Ok(file)
    }

    fn root(&self) -> PathBuf {
        self.directory.join("roots").join(&self.owner)
    }

    /// Preserve both sides of a snapshot rename until it has synced.
    pub(crate) fn protect(
        &self,
        previous: Option<[u8; 32]>,
        next: [u8; 32],
    ) -> Result<(), SnapshotError> {
        let roots = previous.into_iter().chain([next]).collect::<Vec<_>>();
        let bytes = postcard::to_stdvec(&roots).map_err(SnapshotError::Encode)?;
        let temporary = self.root().with_extension("tmp");
        let mut file = Writer::create(&temporary, self.key.as_ref())?;
        std::io::Write::write_all(&mut file, &bytes)?;
        file.finish()?.sync_all()?;
        fs_err::rename(temporary, self.root())?;
        sync_dir(&self.directory.join("roots"))?;
        Ok(())
    }

    pub(crate) fn collect(
        &self,
        checkpoint: &RunCheckpoint,
        root: &object_store::path::Path,
        executor: &tokio::runtime::Handle,
    ) -> Result<(), super::RuntimeError> {
        let file = fs_err::OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.directory.join("collection.lock"))
            .map_err(SnapshotError::Io)?;
        match file.file().try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
            Err(std::fs::TryLockError::Error(error)) => return Err(SnapshotError::Io(error).into()),
        }
        // A replica from an earlier build must register its durable snapshot first.
        let replicas = self
            .directory
            .parent()
            .ok_or_else(|| {
                SnapshotError::Io(io::Error::other("shared snapshot directory has no parent"))
            })?
            .join("replicas");
        for replica in fs_err::read_dir(replicas).map_err(SnapshotError::Io)? {
            let replica = replica.map_err(SnapshotError::Io)?;
            if !self.directory.join("roots").join(replica.file_name()).exists() {
                return Ok(());
            }
        }
        let mut protected = Vec::new();
        for entry in fs_err::read_dir(self.directory.join("roots")).map_err(SnapshotError::Io)? {
            let path = entry.map_err(SnapshotError::Io)?.path();
            if path.extension().is_some_and(|extension| extension == "tmp") {
                continue;
            }
            let mut bytes = Vec::new();
            Reader::open(&path, self.key.as_ref())
                .map_err(SnapshotError::Io)?
                .read_to_end(&mut bytes)
                .map_err(SnapshotError::Io)?;
            let roots: Vec<[u8; 32]> =
                postcard::from_bytes(&bytes).map_err(super::RuntimeError::RunCheckpointCodec)?;
            protected.extend(roots);
        }
        executor.block_on(checkpoint.collect_shared(root, &protected))?;
        Ok(())
    }

    pub(crate) fn digest(
        file: &std::path::Path,
        key: Option<&basisdb_crypto::ClusterKey>,
    ) -> Result<Option<[u8; 32]>, SnapshotError> {
        match snapshot::read_file(file, key) {
            Ok((_, state)) => Ok(state.snapshot_runs),
            Err(SnapshotError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use basisdb_mvcc::{Events, Op, Txn, Value};
    use basisdb_storage::{Engine, EngineOptions};
    use object_store::local::LocalFileSystem;
    use std::sync::Arc;

    use super::*;

    /// A transfer and a lagging replica protect a retired snapshot through collection.
    #[test]
    fn preserve_snapshot_until_its_last_root_and_transfer_release() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let shared = directory.path().join("ranges/1/shared");
        let gc = SnapshotGc::new(shared.clone(), "1".into(), None);
        let lagging = SnapshotGc::new(shared.clone(), "2".into(), None);
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
        let store = Arc::new(LocalFileSystem::new_with_prefix(directory.path())?);
        let root = object_store::path::Path::from("ranges/1/shared");
        let mut engine = runtime.block_on(Engine::open(
            store.clone(),
            "ranges/1/replicas/1".into(),
            EngineOptions::default(),
        ))?;
        let write = |value| Txn {
            success: vec![Op::Put { key: b"k".to_vec(), value: Value::Bytes(vec![value; 4096]) }],
            ..Txn::default()
        };
        runtime.block_on(engine.apply(1, write(1), Events::Skip))?;
        runtime.block_on(engine.flush(1))?;
        let hold = gc.hold()?;
        let old = runtime.block_on(engine.capture_checkpoint()?.publish(&root))?;
        gc.protect(None, old)?;
        lagging.protect(None, old)?;
        drop(hold);
        runtime.block_on(engine.apply(2, write(2), Events::Skip))?;
        runtime.block_on(engine.flush(2))?;
        engine.compact(2)?;
        runtime.block_on(engine.compact_runs(0..2))?;
        let checkpoint = engine.capture_checkpoint()?;
        let hold = gc.hold()?;
        let next = runtime.block_on(checkpoint.publish(&root))?;
        gc.protect(Some(old), next)?;
        gc.protect(None, next)?;
        drop(hold);
        gc.collect(&checkpoint, &root, runtime.handle())?;
        let transfer = gc.hold()?;
        lagging.protect(None, next)?;
        gc.collect(&checkpoint, &root, runtime.handle())?;
        let mut restored = runtime.block_on(Engine::open(
            store.clone(),
            "restored".into(),
            EngineOptions::default(),
        ))?;
        runtime.block_on(restored.restore_checkpoint(&root, old))?;
        drop(transfer);
        gc.collect(&checkpoint, &root, runtime.handle())?;
        let mut missing = runtime.block_on(Engine::open(
            store.clone(),
            "missing".into(),
            EngineOptions::default(),
        ))?;
        assert!(runtime.block_on(missing.restore_checkpoint(&root, old)).is_err());
        runtime.block_on(missing.restore_checkpoint(&root, next))?;
        assert_eq!(
            runtime.block_on(missing.reader().get(b"k", 2))?.unwrap().record.value,
            Value::Bytes(vec![2; 4096]),
        );
        let protected_before = fs_err::read_dir(shared.join("runs"))?.count();
        lagging.protect(None, [255; 32])?;
        assert!(gc.collect(&checkpoint, &root, runtime.handle()).is_err());
        assert_eq!(fs_err::read_dir(shared.join("runs"))?.count(), protected_before);
        Ok(())
    }
}
