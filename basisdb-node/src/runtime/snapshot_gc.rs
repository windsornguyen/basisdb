//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Filesystem-backed snapshot roots and a cross-process collection barrier.

use std::io;
use std::path::PathBuf;

use basisdb_storage::RunCheckpoint;
use fs_err::File;

use crate::snapshot::{self, SnapshotError};
use crate::store::sync_dir;

#[derive(Clone)]
pub(crate) struct SnapshotGc {
    directory: PathBuf,
    owner: String,
}

impl SnapshotGc {
    pub(crate) async fn acquire(gc: Option<Self>) -> Result<Option<File>, SnapshotError> {
        tokio::task::spawn_blocking(move || gc.as_ref().map(Self::hold).transpose())
            .await
            .map_err(|error| SnapshotError::Io(io::Error::other(error)))?
    }

    pub(crate) fn new(directory: PathBuf, owner: String) -> Self {
        Self { directory, owner }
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
        let mut file = File::create(&temporary)?;
        std::io::Write::write_all(&mut file, &bytes)?;
        file.sync_all()?;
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
            let bytes = fs_err::read(path).map_err(SnapshotError::Io)?;
            let roots: Vec<[u8; 32]> =
                postcard::from_bytes(&bytes).map_err(super::RuntimeError::RunCheckpointCodec)?;
            protected.extend(roots);
        }
        executor.block_on(checkpoint.collect_shared(root, &protected))?;
        Ok(())
    }

    pub(crate) fn digest(file: &std::path::Path) -> Result<Option<[u8; 32]>, SnapshotError> {
        match snapshot::read_file(file) {
            Ok((_, state)) => Ok(state.snapshot_runs),
            Err(SnapshotError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}
