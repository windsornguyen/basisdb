//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The applier, which owns writes to the key-value state, and the image writer, which owns the
//! snapshot file.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};

use std::net::SocketAddr;

use connectrpc::ConnectError;
use dedalus_raft::{Command, LogIndex, SnapshotMeta, Term};
use tokio::sync::RwLock;
use tracing::warn;

use super::calls::encode;
use super::inputs::{Input, Refusal, Reply};
use super::ready::{Applying, Batch};
use super::runs::{self, RunStore};
use super::snapshot::SnapshotFile;
use super::{RuntimeError, Shared};
use crate::command::{KvApplyResult, KvCommand, KvEntry, KvState};
use crate::config::NodeConfig;
use crate::incarnation::Slot;
use crate::snapshot::Image;

pub(super) struct Applier {
    pub(super) executor: tokio::runtime::Handle,
    pub(super) runs: Option<RunStore>,
    pub(super) state: Arc<RwLock<KvState>>,
    pub(super) shared: Arc<Shared>,
    pub(super) inputs: Sender<Input>,
    pub(super) images: Sender<ImageJob>,
    pub(super) config: NodeConfig,
    /// Set from handing an image to the writer until it finishes, so one is written at a time.
    pub(super) imaging: Arc<AtomicBool>,
    /// The index of the newest image taken or snapshot installed.
    pub(super) imaged: LogIndex,
    pub(super) applied: LogIndex,
    /// What a snapshot of the state at `applied` covers.
    pub(super) meta: SnapshotMeta,
    pub(super) waiters: HashMap<LogIndex, (Term, Reply<KvApplyResult>)>,
}

impl Applier {
    /// Apply what the Ready loop hands over, in order, until it says stop.
    pub(super) fn run(&mut self, applies: &Receiver<Applying>) -> Result<(), RuntimeError> {
        while let Ok(applying) = applies.recv() {
            match applying {
                Applying::Wait(index, term, reply) => {
                    self.waiters.insert(index, (term, reply));
                }
                Applying::Fail(above) => self.fail(above),
                Applying::Install(meta, state) => self.install(meta, *state)?,
                Applying::Apply(batch) => self.apply(batch)?,
                Applying::Imaged => self.image()?,
                Applying::RunWritten(meta, result) => self.install_run(meta, *result)?,
                Applying::RunsCompacted(meta, result) => self.install_compaction(meta, *result)?,
                Applying::Stop => break,
            }
        }
        Ok(())
    }

    fn fail(&mut self, above: LogIndex) {
        for (_, (_, reply)) in self.waiters.extract_if(|index, _| *index > above) {
            let _ = reply.send(Err(Refusal::LeadershipChanged));
        }
    }

    fn install(&mut self, meta: SnapshotMeta, mut restored: KvState) -> Result<(), RuntimeError> {
        let index = meta.index;
        let mut state = self.state.blocking_write();
        if let Some(runs) = &mut self.runs {
            let digest =
                restored.snapshot_runs.ok_or(crate::snapshot::SnapshotError::StoreMismatch)?;
            restored = self.executor.block_on(runs.restore(&meta, digest))?;
        }
        for (slot, addr) in &restored.peers {
            self.shared.transport.add(*slot, *addr);
        }
        for (slot, addr) in &restored.clients {
            self.shared.route_client(*slot, *addr);
        }
        restored.changes = crate::watch::Changes::new(self.config.store.watch_buffer);
        restored.snapshots_installed = state.snapshots_installed + 1;
        *state = restored;
        drop(state);
        if index > self.applied {
            self.applied = index;
            self.meta = meta;
        }
        self.imaged = self.imaged.max(index);
        let _ = self.inputs.send(Input::Applied(index));
        Ok(())
    }

    /// Apply each entry past `applied` once, in log order, completing its waiter.
    fn apply(&mut self, batch: Batch) -> Result<(), RuntimeError> {
        let Batch { entries, through, meta, leading } = batch;
        for (index, term, command) in entries {
            if index <= self.applied {
                continue;
            }
            let result = self.apply_one(index, &command, leading)?;
            if let Some((waited, reply)) = self.waiters.remove(&index) {
                let _ = reply.send(answer(waited, term, result));
            }
        }
        if through > self.applied {
            self.applied = through;
            self.meta = meta;
        }
        let _ = self.inputs.send(Input::Applied(self.applied));
        self.image()
    }

    /// Image the state once enough entries applied past the last image and no write is in
    /// flight. A write finishing wakes this again, so the tail is imaged without a new entry.
    fn image(&mut self) -> Result<(), RuntimeError> {
        let full = self.runs.as_ref().is_some_and(|runs| {
            runs.engine.memtable_bytes() >= runs::FLUSH_BYTES
                || (!self.config.retention.is_empty()
                    && runs.engine.reader().watermark() > runs.engine.manifest().watermark)
        });
        if self.applied <= self.imaged
            || (!full && self.applied - self.imaged < self.config.snapshot_entries)
            || self.imaging.swap(true, Ordering::AcqRel)
        {
            return Ok(());
        }
        self.imaged = self.applied;
        let state = self.state.blocking_read();
        if let Some(runs) = &mut self.runs {
            let mut checkpoint = postcard::to_stdvec(&(&self.meta, &*state))
                .map_err(RuntimeError::RunCheckpointCodec)?;
            if let Some(fence) = state.write_fence {
                checkpoint = postcard::to_extend(&fence, checkpoint)
                    .map_err(RuntimeError::RunCheckpointCodec)?;
            }
            let frozen =
                runs.engine.freeze_checkpoint(runs.engine.reader().applied(), checkpoint)?;
            let (meta, inputs) = (self.meta.clone(), self.inputs.clone());
            self.executor.spawn(async move {
                let _ = inputs.send(Input::RunWritten(meta, Box::new(frozen.write().await)));
            });
        } else {
            let image = Image::new(self.meta.clone(), &state)?;
            let _ = self.images.send(ImageJob::Memory(image));
        }
        Ok(())
    }

    fn install_run(
        &mut self,
        meta: SnapshotMeta,
        result: Result<basisdb_storage::WrittenFlush, basisdb_storage::Error>,
    ) -> Result<(), RuntimeError> {
        if meta.index != self.imaged {
            self.imaging.store(false, Ordering::Release);
            return self.image();
        }
        let runs = self.runs.as_mut().ok_or(RuntimeError::MissingRunCheckpoint)?;
        let previous_watermark = runs.engine.manifest().watermark;
        runs::installed(self.executor.block_on(runs.engine.install_flush(result?)))?;
        if !self.config.retention.is_empty() {
            if previous_watermark < runs.engine.manifest().watermark {
                runs::installed(self.executor.block_on(runs.engine.reclaim_covered_runs()))?;
                if let Some(compaction) =
                    self.executor.block_on(runs.engine.prepare_retention_compaction())?
                {
                    let inputs = self.inputs.clone();
                    let executor = self.executor.clone();
                    self.executor.spawn_blocking(move || {
                        let result = executor.block_on(compaction.run());
                        let _ = inputs.send(Input::RunsCompacted(meta, Box::new(result)));
                    });
                    return Ok(());
                }
            }
            self.executor.block_on(runs.engine.sweep())?;
        }
        let checkpoint = runs.engine.capture_checkpoint()?;
        let _ = self.images.send(ImageJob::Runs(meta, checkpoint, runs.shared.clone()));
        Ok(())
    }

    fn install_compaction(
        &mut self,
        meta: SnapshotMeta,
        result: Result<basisdb_storage::Compacted, basisdb_storage::Error>,
    ) -> Result<(), RuntimeError> {
        if meta.index != self.imaged {
            self.imaging.store(false, Ordering::Release);
            return self.image();
        }
        let runs = self.runs.as_mut().ok_or(RuntimeError::MissingRunCheckpoint)?;
        runs::installed(self.executor.block_on(runs.engine.install(result?)))?;
        self.executor.block_on(runs.engine.sweep())?;
        let checkpoint = runs.engine.capture_checkpoint()?;
        let _ = self.images.send(ImageJob::Runs(meta, checkpoint, runs.shared.clone()));
        Ok(())
    }

    fn apply_one(
        &mut self,
        index: LogIndex,
        command: &Command,
        leading: bool,
    ) -> Result<Result<KvApplyResult, connectrpc::ConnectError>, RuntimeError> {
        // The apply thread runs each command to completion before releasing the state.
        let applied = self.executor.block_on(apply_entry(
            &mut self.state.blocking_write(),
            index,
            command,
            self.runs.as_mut().map(|runs| &mut runs.engine),
        ));
        if let Err(error) = &applied.result
            && error.source_arc().is_some_and(|source| source.is::<basisdb_storage::Error>())
        {
            return Err(RuntimeError::ApplyStorage(error.clone()));
        }
        if leading {
            self.compact_history(applied.before, applied.after);
        }
        if let (Some((slot, raft_addr, client_addr)), Ok(_)) = (applied.route, &applied.result) {
            self.shared.transport.add(slot, raft_addr);
            self.shared.route_client(slot, client_addr);
        }
        Ok(applied.result)
    }

    /// Each time the store's revision passes a multiple of a tenth of `retain_versions`, propose
    /// discarding the history older than `retain_versions`. Compaction is a log entry, so every
    /// replica discards the same history at the same index, and it writes no key, so it never
    /// triggers another.
    fn compact_history(&self, before: LogIndex, after: LogIndex) {
        let retain = self.config.store.retain_versions;
        let every = (retain / 10).max(1);
        let below = after.saturating_sub(retain);
        if below == 0 || before / every == after / every {
            return;
        }
        // Nothing waits for the result: a refused or lost compaction is retried at the next tenth.
        match encode(KvCommand::Compact { below }) {
            Ok(command) => {
                let _ =
                    self.inputs.send(Input::Propose(command, tokio::sync::oneshot::channel().0));
            }
            Err(error) => warn!(%error, below, "could not propose compaction"),
        }
    }
}

/// A waiter's answer from the entry that applied at its index. Only an entry with the waiter's
/// term is its own (§3.6.2 Leader Append-Only and §3.5 Log Matching).
pub(crate) fn answer(
    waited: Term,
    term: Term,
    result: Result<KvApplyResult, connectrpc::ConnectError>,
) -> Result<KvApplyResult, Refusal> {
    if waited == term { result.map_err(Refusal::Applied) } else { Err(Refusal::Superseded) }
}

/// Write each image and put it in place unless a newer snapshot is there, then let the log drop
/// what it covers, less `keep` entries a lagging follower can still catch up from. The file lands
/// first, so on restart it never trails the WAL.
pub(super) enum ImageJob {
    Memory(Image),
    Runs(SnapshotMeta, basisdb_storage::RunCheckpoint, object_store::path::Path),
}

pub(super) fn write_images(
    images: &Receiver<ImageJob>,
    snapshot: &SnapshotFile,
    imaging: &AtomicBool,
    inputs: &Sender<Input>,
    executor: &tokio::runtime::Handle,
    keep: u64,
) -> Result<(), RuntimeError> {
    while let Ok(job) = images.recv() {
        let hold = snapshot.gc.as_ref().map(super::snapshot_gc::SnapshotGc::hold).transpose()?;
        let (image, published) = match job {
            ImageJob::Memory(image) => (image, None),
            ImageJob::Runs(meta, checkpoint, root) => {
                let image = Image::reference(meta, executor.block_on(checkpoint.publish(&root))?);
                (image, Some((checkpoint, root)))
            }
        };
        let index = image.meta.index;
        let temp = crate::snapshot::write_temp(&snapshot.dir, &image)?;
        snapshot.place(&temp, index)?;
        drop(hold);
        if let (Some(gc), Some((checkpoint, root))) = (&snapshot.gc, published) {
            gc.collect(&checkpoint, &root, executor)?;
        }
        imaging.store(false, Ordering::Release);
        let _ = inputs.send(Input::Compacted(index.saturating_sub(keep)));
    }
    Ok(())
}

impl Shared {
    fn route_client(&self, slot: Slot, client_addr: SocketAddr) {
        match self.clients.write() {
            Ok(mut clients) => clients.insert(slot, client_addr),
            Err(_poisoned) => std::process::abort(),
        };
    }
}

/// What applying one entry changed, for the applier to act on.
struct Applied {
    before: LogIndex,
    after: LogIndex,
    route: Option<(Slot, SocketAddr, SocketAddr)>,
    result: Result<KvApplyResult, ConnectError>,
}

async fn apply_entry(
    state: &mut KvState,
    index: LogIndex,
    command: &Command,
    engine: Option<&mut basisdb_storage::Engine>,
) -> Applied {
    let before = state.read_store().applied();
    let Ok(entry) = postcard::from_bytes::<KvEntry>(&command.0) else {
        let result = Err(ConnectError::internal("invalid Raft command payload"));
        return Applied { before, after: before, route: None, result };
    };
    let route = match &entry.command {
        KvCommand::SetPeer { slot, raft_addr, client_addr, .. } => {
            Some((*slot, *raft_addr, *client_addr))
        }
        _ => None,
    };
    let result = state.apply_command(index, entry, engine).await;
    Applied { before, after: state.read_store().applied(), route, result }
}
