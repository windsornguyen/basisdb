//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The engine: one range replica's versions in a memtable and sorted runs.
//!
//! `Engine` owns the writer's state, so every write takes `&mut self` and
//! no lock orders writers. A `Reader` shares the published view, and reads
//! and pins run from any task while the writer works.

use std::collections::HashSet;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use basisdb_mvcc::{Event, KeyValue, Page, VersionError};
use futures_util::TryStreamExt;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};

use crate::Revision;
use crate::cache::BlockCache;
use crate::error::Error;
use crate::events;
use crate::flush::Frozen;
use crate::manifest::{self, FileRef, Manifest};
use crate::memtable::Memtable;
use crate::read::View;
use crate::run::Run;
use crate::span::Span;
use crate::writer::Parts;

pub(crate) const RUNS: &str = "runs";

#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// A data block closes once it holds this many bytes.
    pub block_bytes: usize,
    /// Decoded data blocks the engine keeps in RAM.
    pub cache_bytes: u64,
}

impl Default for EngineOptions {
    fn default() -> Self {
        EngineOptions { block_bytes: 16 * 1024, cache_bytes: 256 * 1024 * 1024 }
    }
}

/// The state readers and the writer share.
#[derive(Debug)]
pub(crate) struct Shared {
    pub(crate) store: Arc<dyn ObjectStore>,
    pub(crate) root: Path,
    pub(crate) options: EngineOptions,
    pub(crate) cache: Arc<BlockCache>,
    view: RwLock<Arc<View>>,
    /// Published after a transaction's last write, so a reader at or below
    /// it sees whole transactions.
    pub(crate) applied: AtomicU64,
    pub(crate) watermark: AtomicU64,
    next_run: AtomicU64,
}

impl Shared {
    pub(crate) fn view(&self) -> Arc<View> {
        // A panic cannot leave the view half-written: a swap replaces it whole.
        self.view.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    pub(crate) fn publish_view(&self, view: View) {
        *self.view.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(view);
    }

    /// A number no other run or output file of this process carries.
    pub(crate) fn claim_id(&self) -> u64 {
        self.next_run.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn adopt(&self, file: FileRef, parts: Parts) -> Run {
        let (store, cache) = (self.store.clone(), self.cache.clone());
        Run::loaded(self.claim_id(), file, &self.root, store, cache, parts)
    }
}

/// The single writer of one replica: `apply`, `compact`, `flush`,
/// compactions and sweeps.
#[derive(Debug)]
pub struct Engine {
    pub(crate) shared: Arc<Shared>,
    reader: Reader,
    pub(crate) manifest: Manifest,
    /// Runs a swap retired, deleted once no read holds them.
    pub(crate) retired: Vec<Arc<Run>>,
    pub(crate) frozen: Option<Frozen>,
    /// A cancelled or failed commit may still reach the store.
    committing: bool,
}

impl Engine {
    /// Open the replica under `root`. Booting reads only the manifest, and
    /// each run loads its metadata on first use.
    pub async fn open(
        store: Arc<dyn ObjectStore>,
        root: Path,
        options: EngineOptions,
    ) -> Result<Engine, Error> {
        let manifest = manifest::load(&*store, &root).await?;
        let cache = Arc::new(BlockCache::new(options.cache_bytes));
        let runs = (0_u64..)
            .zip(&manifest.runs)
            .map(|(id, file)| {
                Arc::new(Run::lazy(id, file.clone(), &root, store.clone(), cache.clone()))
            })
            .collect::<Vec<_>>();
        let shared = Arc::new(Shared {
            next_run: AtomicU64::new(runs.len() as u64),
            view: RwLock::new(Arc::new(View { memtables: vec![Arc::default()], runs })),
            applied: AtomicU64::new(manifest.applied),
            watermark: AtomicU64::new(manifest.watermark),
            store,
            root,
            options,
            cache,
        });
        let reader = Reader { shared: shared.clone() };
        Ok(Engine {
            shared,
            reader,
            manifest,
            retired: Vec::new(),
            frozen: None,
            committing: false,
        })
    }

    /// A handle for reads and pins from any task.
    pub fn reader(&self) -> &Reader {
        &self.reader
    }

    /// The current manifest: the runs newest first, the applied position
    /// and the recorded watermark.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub(crate) fn active(&self) -> Arc<Memtable> {
        self.shared.view().active().clone()
    }

    /// The active memtable's bytes, entry overhead included, for flush scheduling.
    pub fn memtable_bytes(&self) -> u64 {
        self.active().bytes()
    }

    /// Raise the watermark to `below`. A compaction removes what no read at
    /// or above it can see, and the next manifest swap records it.
    pub fn compact(&mut self, below: Revision) -> Result<(), Error> {
        self.check_writer()?;
        let applied = self.reader.applied();
        if below > applied {
            return Err(VersionError::Future { requested: below, applied }.into());
        }
        let watermark = self.reader.watermark();
        if below < watermark {
            return Err(VersionError::Compacted { requested: below, watermark }.into());
        }
        self.shared.watermark.store(below, Ordering::Release);
        Ok(())
    }

    /// Delete every retired run no read holds, and every run file the
    /// manifest does not name, which a crash or a dropped compaction left.
    pub async fn sweep(&mut self) -> Result<(), Error> {
        self.check_writer()?;
        let (held, doomed): (Vec<_>, Vec<_>) =
            self.retired.drain(..).partition(|run| Arc::strong_count(run) > 1);
        self.retired = held;
        for run in &doomed {
            delete(&*self.shared.store, run.location()).await?;
        }
        let mut live: HashSet<Path> =
            self.retired.iter().map(|run| run.location().clone()).collect();
        live.extend(self.shared.view().runs.iter().map(|run| run.location().clone()));
        if let Some(path) = self.frozen.as_ref().and_then(|frozen| frozen.output.upgrade()) {
            live.insert((*path).clone());
        }
        let prefix = self.shared.root.clone().join(RUNS);
        let listed: Vec<_> = self
            .shared
            .store
            .list(Some(&prefix))
            .try_collect()
            .await
            .map_err(|error| Error::store(&prefix, error))?;
        for meta in listed.into_iter().filter(|meta| !live.contains(&meta.location)) {
            delete(&*self.shared.store, &meta.location).await?;
        }
        Ok(())
    }

    pub(crate) fn check_writer(&self) -> Result<(), Error> {
        if self.committing { Err(Error::CommitUncertain) } else { Ok(()) }
    }

    pub(crate) async fn commit(&mut self, next: Manifest) -> Result<(), Error> {
        self.check_writer()?;
        self.committing = true;
        manifest::commit(&*self.shared.store, &self.shared.root, &next).await?;
        self.manifest = next;
        self.committing = false;
        Ok(())
    }
}

pub(crate) fn join_path(root: &Path, relative: &str) -> Path {
    Path::from_iter(root.parts().chain(Path::from(relative).parts()))
}

pub(crate) async fn delete(store: &dyn ObjectStore, path: &Path) -> Result<(), Error> {
    match store.delete(path).await {
        Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
        Err(error) => Err(Error::store(path, error)),
    }
}

/// Reads and pins at any published revision.
#[derive(Debug, Clone)]
pub struct Reader {
    shared: Arc<Shared>,
}

impl Reader {
    /// Account for all visible runs and both active and sealed memory.
    pub fn bytes(&self) -> u64 {
        let view = self.shared.view();
        view.memtables.iter().map(|table| table.bytes()).sum::<u64>()
            + view.runs.iter().map(|run| run.file.bytes).sum::<u64>()
    }

    pub fn applied(&self) -> Revision {
        self.shared.applied.load(Ordering::Acquire)
    }

    pub fn watermark(&self) -> Revision {
        self.shared.watermark.load(Ordering::Acquire)
    }

    /// A view that answers reads at `at`. The view is taken after `applied`
    /// and before the watermark, so it holds every version at or below `at`
    /// and no compaction has removed one a read at `at` needs.
    fn open_view(&self, at: Revision) -> Result<Arc<View>, Error> {
        let applied = self.applied();
        let view = self.shared.view();
        let watermark = self.watermark();
        if at > applied {
            return Err(VersionError::Future { requested: at, applied }.into());
        }
        if at < watermark {
            return Err(VersionError::Compacted { requested: at, watermark }.into());
        }
        Ok(view)
    }

    pub async fn get(&self, key: &[u8], at: Revision) -> Result<Option<KeyValue>, Error> {
        self.open_view(at)?.get(key, at).await
    }

    pub async fn scan(&self, span: &Span, at: Revision, limit: usize) -> Result<Page, Error> {
        self.open_view(at)?.scan(span, at, limit).await
    }

    /// Every put and delete in `span` at applied revisions in `revisions`,
    /// in revision order and then key order. The first revision must exceed
    /// the watermark.
    pub async fn events(
        &self,
        span: &Span,
        revisions: RangeInclusive<Revision>,
    ) -> Result<Vec<Event>, Error> {
        let (start, end) = revisions.into_inner();
        let through = self.applied().min(end);
        let view = self.shared.view();
        let watermark = self.watermark();
        if start <= watermark {
            return Err(VersionError::Compacted { requested: start, watermark }.into());
        }
        events::collect(&view, span, start, through).await
    }

    /// Hold the versions a read at `at` sees until the pin drops.
    pub fn pin(&self, at: Revision) -> Result<EnginePin, Error> {
        Ok(EnginePin { view: self.open_view(at)?, version: at })
    }
}

/// A read that holds its files: compaction may raise the watermark past it,
/// but its view keeps every version it reads.
#[derive(Debug, Clone)]
pub struct EnginePin {
    view: Arc<View>,
    version: Revision,
}

impl EnginePin {
    pub fn version(&self) -> Revision {
        self.version
    }

    pub async fn get(&self, key: &[u8]) -> Result<Option<KeyValue>, Error> {
        self.view.get(key, self.version).await
    }

    pub async fn scan(&self, span: &Span, limit: usize) -> Result<Page, Error> {
        self.view.scan(span, self.version, limit).await
    }

    /// The live keys in `span`.
    pub async fn count(&self, span: &Span) -> Result<usize, Error> {
        self.view.count(span, self.version).await
    }
}
