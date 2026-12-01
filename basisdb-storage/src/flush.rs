//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Flushes and compactions: each writes its file whole, then swaps the
//! manifest to name it, then publishes the view readers load.
//!
//! A flush rotates the memtable before writing, so applies can continue
//! until the finished run is installed.
//!
//! A compaction runs in three steps. `prepare_compaction` takes the window,
//! `Compaction::run` merges it while the writer keeps applying, and
//! `install` swaps the output in.

use std::ops::{Bound, Range};
use std::sync::{Arc, Weak};

use object_store::path::Path;

use crate::Revision;
use crate::compact;
use crate::engine::{Engine, RUNS, Shared, join_path};
use crate::error::Error;
use crate::fragments::Fragments;
use crate::key;
use crate::manifest::{self, FileRef, Manifest};
use crate::memtable::Memtable;
use crate::read::View;
use crate::run::Run;
use crate::writer::{Parts, RunWriter};

/// A run file being written, created on its first entry.
struct Output {
    shared: Arc<Shared>,
    path: Arc<Path>,
    location: String,
    expected: u64,
    writer: Option<RunWriter>,
}

impl Output {
    fn new(
        shared: &Arc<Shared>,
        span: (Revision, Revision),
        sequence: u64,
        expected: u64,
    ) -> Output {
        let id = shared.claim_id();
        let location = format!("{RUNS}/{:020}-{:020}-{sequence:020}-{id}", span.0, span.1);
        let path = Arc::new(join_path(&shared.root, &location));
        Output { shared: shared.clone(), path, location, expected, writer: None }
    }

    async fn open_writer(&mut self) -> Result<RunWriter, Error> {
        let block_bytes = self.shared.options.block_bytes;
        RunWriter::create(&self.shared.store, &self.path, self.expected, block_bytes).await
    }

    async fn add(&mut self, stored: &[u8], value: &[u8]) -> Result<(), Error> {
        if self.writer.is_none() {
            self.writer = Some(self.open_writer().await?);
        }
        match &mut self.writer {
            Some(writer) => writer.add(stored, value).await,
            None => Ok(()),
        }
    }

    /// The finished file, or none when it holds nothing.
    async fn finish(
        mut self,
        fragments: Fragments,
        level: u8,
        log_span: (Revision, Revision),
    ) -> Result<Option<(FileRef, Parts)>, Error> {
        if self.writer.is_none() && fragments.is_empty() {
            return Ok(None);
        }
        let writer = match self.writer.take() {
            Some(writer) => writer,
            None => self.open_writer().await?,
        };
        Ok(Some(writer.finish(fragments, level, log_span, &self.location).await?))
    }
}

impl Engine {
    /// Seal every version at or below `through` into a level-0 run and make
    /// the manifest name it with `through` applied.
    pub async fn flush(&mut self, through: Revision) -> Result<(), Error> {
        let written = self.freeze_flush(through)?.write().await?;
        self.install_flush(written).await
    }

    /// Rotate the active memtable. If writing fails or its handle is dropped,
    /// freeze the same revision again to retry the sealed memtable.
    pub fn freeze_flush(&mut self, through: Revision) -> Result<FrozenFlush, Error> {
        if !self.manifest.checkpoint.is_empty() {
            return Err(Error::CheckpointRequired);
        }
        self.freeze(through, Arc::default())
    }

    /// Freeze the current applied revision with its caller state. To retry a
    /// failed upload, pass the original revision and checkpoint again.
    pub fn freeze_checkpoint(
        &mut self,
        through: Revision,
        checkpoint: Vec<u8>,
    ) -> Result<FrozenFlush, Error> {
        if checkpoint.is_empty() {
            return Err(Error::CheckpointRequired);
        }
        self.freeze(through, checkpoint.into())
    }

    fn freeze(&mut self, through: Revision, checkpoint: Arc<[u8]>) -> Result<FrozenFlush, Error> {
        self.check_writer()?;
        let (flushed, applied) = (self.manifest.applied, self.reader().applied());
        if through < flushed || through > applied {
            return Err(Error::FlushOutOfRange { through, flushed, applied });
        }
        let view = self.shared.view();
        let (sealed, watermark, partial) = match &self.frozen {
            Some(frozen)
                if frozen.through != through
                    || frozen.output.upgrade().is_some()
                    || frozen.checkpoint != checkpoint =>
            {
                return Err(Error::FlushPending { through: frozen.through });
            }
            Some(frozen) => (frozen.sealed.clone(), frozen.watermark, frozen.partial),
            None if !checkpoint.is_empty() && through != applied => {
                return Err(Error::CheckpointOutOfDate { through, applied });
            }
            None => {
                let sealed = view.active().clone();
                self.shared.publish_view(View {
                    memtables: vec![Arc::default(), sealed.clone()],
                    runs: view.runs.clone(),
                });
                (sealed, self.reader().watermark().min(through), through < applied)
            }
        };
        let output = Output::new(
            &self.shared,
            (flushed, through),
            self.manifest.sequence + 1,
            sealed.len() as u64,
        );
        self.frozen = Some(Frozen {
            through,
            watermark,
            partial,
            checkpoint: checkpoint.clone(),
            sealed: sealed.clone(),
            output: Arc::downgrade(&output.path),
        });
        Ok(FrozenFlush { view, sealed, output, through, flushed, watermark, partial, checkpoint })
    }

    /// Make the run durable in the manifest, then publish it to readers.
    pub async fn install_flush(&mut self, written: WrittenFlush) -> Result<(), Error> {
        let WrittenFlush { through, watermark, path, built, tail, checkpoint } = written;
        let pending = self.frozen.as_ref().and_then(|frozen| frozen.output.upgrade());
        if !pending.is_some_and(|pending| Arc::ptr_eq(&pending, &path)) {
            return Err(Error::FlushSuperseded);
        }
        let view = self.shared.view();
        // Only historical flushes need to join a tail. A flush at the apply
        // boundary reuses the active memtable.
        let active = match tail {
            Some(tail) => {
                view.active().copy_into(&tail);
                Arc::new(tail)
            }
            None => view.active().clone(),
        };
        let mut next = Manifest {
            sequence: self.manifest.sequence + 1,
            applied: through,
            checkpoint,
            ..self.manifest.clone()
        };
        next.watermark = next.watermark.max(watermark);
        let mut runs = view.runs.clone();
        if let Some((file, parts)) = built {
            next.runs.insert(0, file.clone());
            runs.insert(0, Arc::new(self.shared.adopt(file, parts)));
        }
        self.commit(next).await?;
        self.frozen = None;
        self.shared.publish_view(View { memtables: vec![active], runs });
        self.prune_manifests().await
    }

    /// Take the adjacent runs at `window` of the newest-first run list for
    /// a compaction at the current watermark.
    pub fn prepare_compaction(&self, window: Range<usize>) -> Result<Compaction, Error> {
        self.check_writer()?;
        let view = self.shared.view();
        let runs = view.runs.len();
        if window.is_empty() || window.end > runs {
            return Err(Error::Window { start: window.start, end: window.end, runs });
        }
        Ok(Compaction {
            shared: self.shared.clone(),
            inputs: view.runs[window.clone()].to_vec(),
            older: view.runs[window.end..].to_vec(),
            watermark: self.reader().watermark().min(self.manifest.applied),
            sequence: self.manifest.sequence + 1,
        })
    }

    /// Compact through the oldest run that may contain partially expired data.
    pub async fn prepare_retention_compaction(&self) -> Result<Option<Compaction>, Error> {
        self.check_writer()?;
        let view = self.shared.view();
        let fragments = compact::fragment_window(&view.runs).await?;
        let watermark = self.manifest.watermark;
        let last = view.runs.iter().rposition(|run| {
            run.file.entries > 0
                && fragments.list().any(|(span, revision)| {
                    revision <= watermark
                        && revision > run.file.timestamps.0
                        && span.overlaps(&run.file.keys)
                })
        });
        last.map(|last| self.prepare_compaction(0..last + 1)).transpose()
    }

    /// Replace a compaction's inputs with its output in the manifest and
    /// the view.
    pub async fn install(&mut self, compacted: Compacted) -> Result<(), Error> {
        let Compacted { inputs, built, watermark } = compacted;
        let view = self.shared.view();
        let first = inputs
            .first()
            .and_then(|input| view.runs.iter().position(|run| Arc::ptr_eq(run, input)));
        let Some(first) = first.filter(|first| {
            let current = view.runs.get(*first..*first + inputs.len());
            current
                .is_some_and(|current| current.iter().zip(&inputs).all(|(a, b)| Arc::ptr_eq(a, b)))
        }) else {
            return Err(Error::Superseded);
        };
        let window = first..first + inputs.len();
        let mut next = Manifest { sequence: self.manifest.sequence + 1, ..self.manifest.clone() };
        next.watermark = next.watermark.max(watermark);
        let mut runs = view.runs.clone();
        let replacement =
            built.map(|(file, parts)| (file.clone(), Arc::new(self.shared.adopt(file, parts))));
        next.runs.splice(window.clone(), replacement.iter().map(|(file, _)| file.clone()));
        runs.splice(window, replacement.into_iter().map(|(_, run)| run));
        self.commit(next).await?;
        self.retired.extend(inputs);
        self.shared.publish_view(View { memtables: view.memtables.clone(), runs });
        self.prune_manifests().await
    }

    pub(crate) async fn prune_manifests(&self) -> Result<(), Error> {
        let sequence = self.manifest.sequence;
        manifest::prune(&*self.shared.store, &self.shared.root, sequence)
            .await
            .map_err(|source| Error::PruneFailed { sequence, source: Box::new(source) })
    }

    /// Merge the adjacent runs at `window` into one, install the output and
    /// sweep what it retired.
    pub async fn compact_runs(&mut self, window: Range<usize>) -> Result<(), Error> {
        let compaction = self.prepare_compaction(window)?;
        let compacted = compaction.run().await?;
        self.install(compacted).await?;
        self.sweep().await
    }

    /// Run the size-tiered policy once. True when it merged a window.
    pub async fn compact_tiered(&mut self) -> Result<bool, Error> {
        let sizes: Vec<u64> = self.shared.view().runs.iter().map(|run| run.file.bytes).collect();
        let Some(window) = compact::pick_tiered(&sizes) else { return Ok(false) };
        self.compact_runs(window).await?;
        Ok(true)
    }

    /// Remove runs fully covered by durable range tombstones at the watermark.
    pub async fn reclaim_covered_runs(&mut self) -> Result<(), Error> {
        self.check_writer()?;
        let view = self.shared.view();
        let fragments = compact::fragment_window(&view.runs).await?;
        let mut next = Manifest { sequence: self.manifest.sequence + 1, ..self.manifest.clone() };
        let hides = |file: &FileRef| fragments.hides(&file.keys, file.timestamps.1, next.watermark);
        let (retired, runs): (Vec<_>, Vec<_>) =
            view.runs.iter().cloned().partition(|run| hides(&run.file));
        if retired.is_empty() {
            return Ok(());
        }
        next.runs.retain(|file| !hides(file));
        self.commit(next).await?;
        self.retired.extend(retired);
        self.shared.publish_view(View { memtables: view.memtables.clone(), runs });
        self.prune_manifests().await
    }
}

#[derive(Debug)]
pub(crate) struct Frozen {
    pub(crate) through: Revision,
    watermark: Revision,
    partial: bool,
    sealed: Arc<Memtable>,
    checkpoint: Arc<[u8]>,
    pub(crate) output: Weak<Path>,
}

/// A sealed memtable whose run can be written without borrowing the engine.
#[must_use]
pub struct FrozenFlush {
    view: Arc<View>,
    sealed: Arc<Memtable>,
    output: Output,
    through: Revision,
    flushed: Revision,
    watermark: Revision,
    partial: bool,
    checkpoint: Arc<[u8]>,
}

/// A finished run awaiting installation in its original engine.
#[derive(Debug)]
#[must_use]
pub struct WrittenFlush {
    path: Arc<Path>,
    through: Revision,
    watermark: Revision,
    built: Option<(FileRef, Parts)>,
    tail: Option<Memtable>,
    checkpoint: Arc<[u8]>,
}

impl FrozenFlush {
    /// Write the sealed revisions and retain any tail above the flush point.
    pub async fn write(self) -> Result<WrittenFlush, Error> {
        let FrozenFlush {
            view,
            sealed,
            mut output,
            through,
            flushed,
            watermark,
            partial,
            checkpoint,
        } = self;
        let tombstones = Fragments::build(
            sealed.copy_tombstones().list().filter(|(_, revision)| *revision <= through),
        );
        write_sealed(&view, &sealed, through, watermark, &mut output).await?;
        let path = output.path.clone();
        let built = output.finish(tombstones, 0, (flushed, through)).await?;
        let tail = partial
            .then(|| sealed.split_above(through))
            .transpose()
            .map_err(|reason| Error::corrupt("memtable", reason))?;
        Ok(WrittenFlush { path, through, watermark, built, tail, checkpoint })
    }
}

/// Stream the memtable's versions at or below `through` into the run. A
/// key whose versions all lie in the memtable, none in any run, flushes
/// nothing when its newest sealed version is a tombstone at or below the
/// watermark.
async fn write_sealed(
    view: &View,
    memtable: &Memtable,
    through: Revision,
    watermark: Revision,
    output: &mut Output,
) -> Result<(), Error> {
    let mut current: Option<Vec<u8>> = None;
    let mut skip = false;
    let mut cursor = memtable.next(Bound::Unbounded, None);
    while let Some((stored, value)) = cursor {
        let decoded = key::decode(&stored).map_err(|r| Error::corrupt("memtable", r))?;
        if decoded.revision <= through {
            if current.as_deref() != Some(decoded.prefix) {
                current = Some(decoded.prefix.to_vec());
                skip = decoded.kind == key::Kind::Tombstone
                    && decoded.revision <= watermark
                    && !probe_runs(view, decoded.prefix).await?;
            }
            if !skip {
                output.add(&stored, &value).await?;
            }
        }
        cursor = memtable.next(Bound::Excluded(&stored), None);
    }
    Ok(())
}

async fn probe_runs(view: &View, prefix: &[u8]) -> Result<bool, Error> {
    let user_key = key::unescape(prefix).map_err(|reason| Error::corrupt("memtable", reason))?;
    compact::probe(&view.runs, &user_key).await
}

/// A window of runs to merge. It holds its inputs, so it runs without the
/// engine while the writer keeps applying.
#[derive(Debug)]
pub struct Compaction {
    shared: Arc<Shared>,
    inputs: Vec<Arc<Run>>,
    older: Vec<Arc<Run>>,
    watermark: Revision,
    sequence: u64,
}

/// A merged window, ready to install.
#[derive(Debug)]
pub struct Compacted {
    inputs: Vec<Arc<Run>>,
    built: Option<(FileRef, Parts)>,
    watermark: Revision,
}

impl Compaction {
    /// Write the window's merged output.
    pub async fn run(self) -> Result<Compacted, Error> {
        let Compaction { shared, inputs, older, watermark, sequence } = self;
        let fragments = compact::fragment_window(&inputs).await?;
        let unhidden = compact::select_unhidden(&inputs, &fragments, watermark);
        let log_span = (
            inputs.iter().map(|run| run.file.log_span.0).min().unwrap_or(0),
            inputs.iter().map(|run| run.file.log_span.1).max().unwrap_or(0),
        );
        let expected = unhidden.iter().map(|run| run.file.entries).sum();
        let level = inputs.iter().map(|run| run.file.level).max().unwrap_or(0).saturating_add(1);
        let mut output = Output::new(&shared, log_span, sequence, expected);
        compact::merge(&unhidden, &older, &fragments, watermark, async |stored, value| {
            output.add(&stored, &value).await
        })
        .await?;
        let kept = compact::trim_fragments(&fragments, &older, watermark);
        let built = output.finish(kept, level, log_span).await?;
        Ok(Compacted { inputs, built, watermark })
    }
}
