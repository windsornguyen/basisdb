//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Shared snapshots name immutable objects by SHA-256.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::TryStreamExt;
use object_store::path::Path;
use object_store::{CopyMode, CopyOptions, ObjectStore, ObjectStoreExt, PutMode, PutOptions};
use sha2::{Digest, Sha256};

use crate::engine::{Engine, RUNS, Shared, join_path};
use crate::error::{Corruption, Error};
use crate::manifest::Manifest;
use crate::read::View;
use crate::run::Run;

const SNAPSHOTS: &str = "snapshots";

/// A durable manifest and the run handles it needs while publishing.
#[derive(Debug)]
pub struct RunCheckpoint {
    shared: Arc<Shared>,
    runs: Vec<Arc<Run>>,
    manifest: Manifest,
}

impl Engine {
    /// Pin the durable state while newer revisions continue applying.
    pub fn capture_checkpoint(&self) -> Result<RunCheckpoint, Error> {
        self.check_writer()?;
        Ok(RunCheckpoint {
            shared: self.shared.clone(),
            runs: self.shared.view().runs.clone(),
            manifest: self.manifest.clone(),
        })
    }

    /// Install a shared snapshot in this replica's private root on the same
    /// object store. Raft must first approve the snapshot's log position.
    pub async fn restore_checkpoint(
        &mut self,
        shared_root: &Path,
        digest: [u8; 32],
    ) -> Result<(), Error> {
        self.check_writer()?;
        let path = shared_root.clone().join(SNAPSHOTS).join(hex(&digest));
        let store = &*self.shared.store;
        let got = store.get(&path).await.map_err(|error| Error::store(&path, error))?;
        let bytes = got.bytes().await.map_err(|error| Error::store(&path, error))?;
        if Sha256::digest(&bytes).as_slice() != digest {
            return Err(Error::corrupt(&path, Corruption::FileDigest));
        }
        let mut next = Manifest::decode(&bytes).map_err(|reason| Error::corrupt(&path, reason))?;
        if next.applied < self.reader().applied() || next.watermark < self.reader().watermark() {
            return Err(Error::StaleCheckpoint);
        }
        next.sequence = self.manifest.sequence + 1;
        let mut runs = Vec::with_capacity(next.runs.len());
        for (position, file) in next.runs.iter_mut().enumerate() {
            let source = join_path(shared_root, &shared_run(&file.sha256));
            file.location =
                format!("{RUNS}/snapshot-{:020}-{position}-{}", next.sequence, hex(&file.sha256));
            let target = join_path(&self.shared.root, &file.location);
            copy_once(store, &source, &target).await?;
            runs.push(Arc::new(Run::lazy(
                self.shared.claim_id(),
                file.clone(),
                &self.shared.root,
                self.shared.store.clone(),
                self.shared.cache.clone(),
            )));
        }
        let prior = self.shared.view();
        self.commit(next).await?;
        self.frozen = None;
        self.retired.extend(prior.runs.iter().cloned());
        self.shared.watermark.store(self.manifest.watermark, Ordering::Release);
        self.shared.publish_view(View { memtables: vec![Arc::default()], runs });
        self.shared.applied.store(self.manifest.applied, Ordering::Release);
        self.prune_manifests().await
    }
}

impl RunCheckpoint {
    /// Collect shared objects unreachable from protected snapshots. The caller
    /// must exclude concurrent publication, restore, and changes to protection.
    pub async fn collect_shared(
        &self,
        shared_root: &Path,
        protected: &[[u8; 32]],
    ) -> Result<(), Error> {
        let store = &*self.shared.store;
        let mut live = HashSet::new();
        for digest in protected {
            let path = shared_root.clone().join(SNAPSHOTS).join(hex(digest));
            let got = store.get(&path).await.map_err(|error| Error::store(&path, error))?;
            let bytes = got.bytes().await.map_err(|error| Error::store(&path, error))?;
            if Sha256::digest(&bytes).as_slice() != digest {
                return Err(Error::corrupt(&path, Corruption::FileDigest));
            }
            let manifest =
                Manifest::decode(&bytes).map_err(|reason| Error::corrupt(&path, reason))?;
            live.insert(path);
            live.extend(
                manifest.runs.iter().map(|file| join_path(shared_root, &shared_run(&file.sha256))),
            );
        }
        for directory in [SNAPSHOTS, RUNS] {
            let prefix = shared_root.clone().join(directory);
            let objects: Vec<_> = store
                .list(Some(&prefix))
                .try_collect()
                .await
                .map_err(|error| Error::store(&prefix, error))?;
            for object in objects {
                if !live.contains(&object.location) {
                    crate::engine::delete(store, &object.location).await?;
                }
            }
        }
        Ok(())
    }

    /// Copy runs to a shared root disjoint from every replica's private root,
    /// then publish the manifest. The returned digest addresses the manifest.
    pub async fn publish(&self, shared_root: &Path) -> Result<[u8; 32], Error> {
        let store = &*self.shared.store;
        let mut manifest = self.manifest.clone();
        for (file, run) in manifest.runs.iter_mut().zip(&self.runs) {
            file.location = shared_run(&file.sha256);
            let target = join_path(shared_root, &file.location);
            copy_once(store, run.location(), &target).await?;
        }
        let bytes = manifest.encode();
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let path = shared_root.clone().join(SNAPSHOTS).join(hex(&digest));
        let options = PutOptions { mode: PutMode::Create, ..PutOptions::default() };
        match store.put_opts(&path, bytes.into(), options).await {
            Ok(_) | Err(object_store::Error::AlreadyExists { .. }) => Ok(digest),
            Err(error) => Err(Error::store(&path, error)),
        }
    }
}

async fn copy_once(store: &dyn ObjectStore, source: &Path, target: &Path) -> Result<(), Error> {
    let options = CopyOptions { mode: CopyMode::Create, ..CopyOptions::default() };
    match store.copy_opts(source, target, options).await {
        Ok(()) | Err(object_store::Error::AlreadyExists { .. }) => Ok(()),
        Err(error) => Err(Error::store(target, error)),
    }
}

fn shared_run(digest: &[u8; 32]) -> String {
    format!("{RUNS}/{}", hex(digest))
}

fn hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(64);
    for byte in digest {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 15)]));
    }
    output
}
