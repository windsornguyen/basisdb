//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Flushes and compactions: each writes its file whole, then swaps the
//! manifest to name it, then swaps the view readers load.

use std::ops::{Bound, Range};
use std::sync::Arc;

use object_store::path::Path;

use crate::Revision;
use crate::compact;
use crate::engine::{Engine, RUNS};
use crate::error::Error;
use crate::fragments::Fragments;
use crate::key;
use crate::manifest::{self, FileRef, Manifest};
use crate::read::View;
use crate::run::Run;
use crate::writer::{Parts, RunWriter};

/// A run file being written, created on its first entry.
struct Output {
    path: Path,
    location: String,
    expected: u64,
    writer: Option<RunWriter>,
}

impl Output {
    fn new(engine: &Engine, span: (Revision, Revision), sequence: u64, expected: u64) -> Output {
        let location = format!("{RUNS}/{:020}-{:020}-{sequence:020}", span.0, span.1);
        let path = engine.inner.root.clone().join(location.as_str());
        Output { path, location, expected, writer: None }
    }

    async fn add(&mut self, engine: &Engine, stored: &[u8], value: &[u8]) -> Result<(), Error> {
        if self.writer.is_none() {
            let writer = RunWriter::create(
                &engine.inner.store,
                &self.path,
                self.expected,
                engine.inner.options.block_bytes,
            )
            .await?;
            self.writer = Some(writer);
        }
        match &mut self.writer {
            Some(writer) => writer.add(stored, value).await,
            None => Ok(()),
        }
    }

    /// The finished file, or none when it holds nothing.
    async fn finish(
        mut self,
        engine: &Engine,
        fragments: Fragments,
        level: u8,
        log_span: (Revision, Revision),
    ) -> Result<Option<(FileRef, Parts)>, Error> {
        if self.writer.is_none() && fragments.is_empty() {
            return Ok(None);
        }
        if self.writer.is_none() {
            self.writer = Some(
                RunWriter::create(
                    &engine.inner.store,
                    &self.path,
                    0,
                    engine.inner.options.block_bytes,
                )
                .await?,
            );
        }
        let Some(writer) = self.writer else { return Ok(None) };
        Ok(Some(writer.finish(fragments, level, log_span, &self.location).await?))
    }
}

impl Engine {
    /// Seal every version at or below `through` into a level-0 run and make
    /// the manifest name it with `through` applied.
    pub async fn flush(&self, through: Revision) -> Result<(), Error> {
        let mut writer = self.inner.writer.lock().await;
        let (flushed, applied) = (writer.manifest.applied, self.applied());
        if through < flushed || through > applied {
            return Err(Error::FlushOutOfRange { through, flushed, applied });
        }
        let view = self.inner.view();
        let watermark = self.watermark().min(through);
        let sequence = writer.manifest.sequence + 1;
        let tombstones = Fragments::build(
            view.memtable.tombstones().tombstones().filter(|(_, revision)| *revision <= through),
        );
        let expected = view.memtable.len() as u64;
        let mut output = Output::new(self, (flushed, through), sequence, expected);
        self.write_sealed(&view, through, watermark, &mut output).await?;
        let built = output.finish(self, tombstones, 0, (flushed, through)).await?;
        let rest = view.memtable.split_above(through).map_err(|r| Error::corrupt("memtable", r))?;
        let mut next = Manifest { sequence, applied: through, ..writer.manifest.clone() };
        next.watermark = next.watermark.max(watermark);
        let mut runs = view.runs.clone();
        if let Some((file, parts)) = built {
            next.runs.insert(0, file.clone());
            runs.insert(0, Arc::new(self.adopt(file, parts)));
        }
        manifest::swap(&*self.inner.store, &self.inner.root, &next).await?;
        writer.manifest = next;
        self.inner.set_view(View { memtable: Arc::new(rest), runs });
        Ok(())
    }

    /// Stream the memtable's versions at or below `through` into the run.
    /// A key whose versions all lie in the memtable, none in any run,
    /// flushes nothing when its newest sealed version is a tombstone at or
    /// below the watermark.
    async fn write_sealed(
        &self,
        view: &View,
        through: Revision,
        watermark: Revision,
        output: &mut Output,
    ) -> Result<(), Error> {
        let memtable = &view.memtable;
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
                        && !held_by_runs(view, decoded.prefix)?;
                }
                if !skip {
                    output.add(self, &stored, &value).await?;
                }
            }
            cursor = memtable.next(Bound::Excluded(&stored), None);
        }
        Ok(())
    }

    fn adopt(&self, file: FileRef, parts: Parts) -> Run {
        let inner = &self.inner;
        Run::new(inner.run_id(), file, &inner.root, inner.store.clone(), inner.cache.clone(), parts)
    }

    /// Merge the adjacent runs at `window` of the newest-first run list
    /// into one, at the current watermark.
    pub async fn compact_runs(&self, window: Range<usize>) -> Result<(), Error> {
        let _compactor = self.inner.compactor.lock().await;
        let (sequence, flushed) = {
            let writer = self.inner.writer.lock().await;
            (writer.manifest.sequence + 1, writer.manifest.applied)
        };
        let view = self.inner.view();
        let runs = view.runs.len();
        if window.is_empty() || window.end > runs {
            return Err(Error::Window { start: window.start, end: window.end, runs });
        }
        let watermark = self.watermark().min(flushed);
        let (inputs, older) = (&view.runs[window.clone()], &view.runs[window.end..]);
        let built = self.merge_window(inputs, older, watermark, sequence).await?;
        self.swap_window(inputs, built, watermark).await?;
        // The view holds the inputs, and a sweep deletes only runs nothing holds.
        drop(view);
        self.sweep().await
    }

    /// Run the size-tiered policy once. True when it merged a window.
    pub async fn compact_tiered(&self) -> Result<bool, Error> {
        let sizes: Vec<u64> = self.inner.view().runs.iter().map(|run| run.file.bytes).collect();
        let Some(window) = compact::tiered(&sizes) else { return Ok(false) };
        self.compact_runs(window).await?;
        Ok(true)
    }

    async fn merge_window(
        &self,
        inputs: &[Arc<Run>],
        older: &[Arc<Run>],
        watermark: Revision,
        sequence: u64,
    ) -> Result<Option<(FileRef, Parts)>, Error> {
        let fragments = compact::window_fragments(inputs);
        let readable = compact::readable(inputs, &fragments, watermark);
        let log_span = (
            inputs.iter().map(|run| run.file.log_span.0).min().unwrap_or(0),
            inputs.iter().map(|run| run.file.log_span.1).max().unwrap_or(0),
        );
        let expected = readable.iter().map(|run| run.file.entries).sum();
        let level = inputs.iter().map(|run| run.file.level).max().unwrap_or(0).saturating_add(1);
        let mut output = Output::new(self, log_span, sequence, expected);
        compact::merge(&readable, older, &fragments, watermark, async |stored, value| {
            output.add(self, &stored, &value).await
        })
        .await?;
        let kept = compact::kept_fragments(&fragments, older, watermark);
        output.finish(self, kept, level, log_span).await
    }

    /// Replace the window's runs with the output in the manifest and the view.
    async fn swap_window(
        &self,
        inputs: &[Arc<Run>],
        built: Option<(FileRef, Parts)>,
        watermark: Revision,
    ) -> Result<(), Error> {
        let mut writer = self.inner.writer.lock().await;
        let view = self.inner.view();
        // Compactions run one at a time and flushes only add newer runs, so
        // the window is still in the view, at the same distance from the oldest run.
        let Some(first) = view.runs.iter().position(|run| Arc::ptr_eq(run, &inputs[0])) else {
            let runs = view.runs.len();
            return Err(Error::Window { start: 0, end: inputs.len(), runs });
        };
        let window = first..first + inputs.len();
        let mut next =
            Manifest { sequence: writer.manifest.sequence + 1, ..writer.manifest.clone() };
        next.watermark = next.watermark.max(watermark);
        let mut runs = view.runs.clone();
        let replacement =
            built.map(|(file, parts)| (file.clone(), Arc::new(self.adopt(file, parts))));
        next.runs.splice(window.clone(), replacement.iter().map(|(file, _)| file.clone()));
        runs.splice(window, replacement.into_iter().map(|(_, run)| run));
        manifest::swap(&*self.inner.store, &self.inner.root, &next).await?;
        writer.manifest = next;
        writer.retired.extend(inputs.iter().cloned());
        self.inner.set_view(View { memtable: view.memtable.clone(), runs });
        Ok(())
    }
}

fn held_by_runs(view: &View, prefix: &[u8]) -> Result<bool, Error> {
    let user_key = key::user_key(prefix).map_err(|reason| Error::corrupt("memtable", reason))?;
    Ok(view.runs.iter().any(|run| run.may_hold(&user_key)))
}
