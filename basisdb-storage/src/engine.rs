//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The engine: one range replica's versions in a memtable and sorted runs.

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
use crate::manifest::{self, Manifest};
use crate::read::View;
use crate::run::Run;
use crate::span::Span;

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

/// One applier calls `apply`, `compact`, `flush` and `compact_runs`. Reads
/// and pins may come from any task at once.
#[derive(Debug, Clone)]
pub struct Engine {
    pub(crate) inner: Arc<Inner>,
}

#[derive(Debug)]
pub(crate) struct Inner {
    pub(crate) store: Arc<dyn ObjectStore>,
    pub(crate) root: Path,
    pub(crate) options: EngineOptions,
    pub(crate) cache: Arc<BlockCache>,
    view: RwLock<Arc<View>>,
    /// Published after a transaction's last write, so a reader at or below
    /// it sees whole transactions.
    pub(crate) applied: AtomicU64,
    pub(crate) watermark: AtomicU64,
    pub(crate) writer: tokio::sync::Mutex<Writer>,
    pub(crate) compactor: tokio::sync::Mutex<()>,
    next_run: AtomicU64,
}

/// State only the writer touches.
#[derive(Debug)]
pub(crate) struct Writer {
    pub(crate) manifest: Manifest,
    /// Runs a swap retired, deleted once no read holds them.
    pub(crate) retired: Vec<Arc<Run>>,
}

impl Engine {
    /// Open the replica under `root` from its current manifest alone, and
    /// delete any run file the manifest does not name.
    pub async fn open(
        store: Arc<dyn ObjectStore>,
        root: Path,
        options: EngineOptions,
    ) -> Result<Engine, Error> {
        let manifest = manifest::load(&*store, &root).await?;
        let cache = Arc::new(BlockCache::new(options.cache_bytes));
        let mut runs = Vec::with_capacity(manifest.runs.len());
        for (id, file) in (0_u64..).zip(&manifest.runs) {
            runs.push(Arc::new(
                Run::open(id, file.clone(), &root, store.clone(), cache.clone()).await?,
            ));
        }
        let opened = runs.len() as u64;
        let inner = Inner {
            store,
            root,
            options,
            cache,
            view: RwLock::new(Arc::new(View { memtable: Arc::default(), runs })),
            applied: AtomicU64::new(manifest.applied),
            watermark: AtomicU64::new(manifest.watermark),
            writer: tokio::sync::Mutex::new(Writer { manifest, retired: Vec::new() }),
            compactor: tokio::sync::Mutex::new(()),
            next_run: AtomicU64::new(opened),
        };
        let engine = Engine { inner: Arc::new(inner) };
        engine.delete_unnamed().await?;
        Ok(engine)
    }

    pub fn applied(&self) -> Revision {
        self.inner.applied.load(Ordering::Acquire)
    }

    pub fn watermark(&self) -> Revision {
        self.inner.watermark.load(Ordering::Acquire)
    }

    /// The memtable's bytes, entry overhead included, which tell the caller
    /// when to flush.
    pub fn memtable_bytes(&self) -> u64 {
        self.inner.view().memtable.bytes()
    }

    /// The runs' manifest entries, newest first.
    pub async fn manifest(&self) -> Manifest {
        self.inner.writer.lock().await.manifest.clone()
    }

    /// A view that answers reads at `at`. The view is taken after `applied`
    /// and before the watermark, so it holds every version at or below `at`
    /// and no compaction has removed one a read at `at` needs.
    fn readable(&self, at: Revision) -> Result<Arc<View>, Error> {
        let applied = self.applied();
        let view = self.inner.view();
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
        self.readable(at)?.get(key, at).await
    }

    pub async fn scan(&self, span: &Span, at: Revision, limit: usize) -> Result<Page, Error> {
        self.readable(at)?.scan(span, at, limit).await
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
        let view = self.inner.view();
        let watermark = self.watermark();
        if start <= watermark {
            return Err(VersionError::Compacted { requested: start, watermark }.into());
        }
        events::collect(&view, span, start, through).await
    }

    /// Hold the versions a read at `at` sees until the pin drops.
    pub fn pin(&self, at: Revision) -> Result<EnginePin, Error> {
        Ok(EnginePin { view: self.readable(at)?, version: at })
    }

    /// Raise the watermark to `below`. A compaction removes what no read at
    /// or above it can see, and the next manifest swap records it.
    pub async fn compact(&self, below: Revision) -> Result<(), Error> {
        let _writer = self.inner.writer.lock().await;
        let applied = self.applied();
        if below > applied {
            return Err(VersionError::Future { requested: below, applied }.into());
        }
        let watermark = self.watermark();
        if below < watermark {
            return Err(VersionError::Compacted { requested: below, watermark }.into());
        }
        self.inner.watermark.store(below, Ordering::Release);
        Ok(())
    }

    /// Delete every retired run no read holds any longer.
    pub async fn sweep(&self) -> Result<(), Error> {
        let doomed = {
            let mut writer = self.inner.writer.lock().await;
            let (held, doomed) =
                writer.retired.drain(..).partition(|run| Arc::strong_count(run) > 1);
            writer.retired = held;
            doomed
        };
        for run in doomed {
            delete(&*self.inner.store, run.location()).await?;
        }
        Ok(())
    }

    async fn delete_unnamed(&self) -> Result<(), Error> {
        let named: std::collections::HashSet<Path> =
            self.inner.view().runs.iter().map(|run| run.location().clone()).collect();
        let prefix = self.inner.root.clone().join(RUNS);
        let listed: Vec<_> = self
            .inner
            .store
            .list(Some(&prefix))
            .try_collect()
            .await
            .map_err(|error| Error::store(&prefix, error))?;
        for meta in listed.into_iter().filter(|meta| !named.contains(&meta.location)) {
            delete(&*self.inner.store, &meta.location).await?;
        }
        Ok(())
    }
}

pub(crate) async fn delete(store: &dyn ObjectStore, path: &Path) -> Result<(), Error> {
    match store.delete(path).await {
        Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
        Err(error) => Err(Error::store(path, error)),
    }
}

impl Inner {
    pub(crate) fn view(&self) -> Arc<View> {
        // A panic cannot leave the view half-written: a swap replaces it whole.
        self.view.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    pub(crate) fn set_view(&self, view: View) {
        *self.view.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(view);
    }

    pub(crate) fn run_id(&self) -> u64 {
        self.next_run.fetch_add(1, Ordering::Relaxed)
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
        Ok(self.scan(span, usize::MAX).await?.kvs.len())
    }
}
