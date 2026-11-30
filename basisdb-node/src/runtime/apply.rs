//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The applier, which owns writes to the key-value state, and the image writer, which owns the
//! snapshot file.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex as StdMutex};

use dedalus_raft::{Command, LogIndex, SnapshotMeta, Term};
use tokio::sync::RwLock;
use tracing::warn;

use super::identity::lock_std;
use super::inputs::{Input, Refusal, Reply};
use super::ready::{Applying, Batch};
use super::{RuntimeError, Shared, apply_entry, encode};
use crate::command::{KvApplyResult, KvCommand, KvState};
use crate::config::NodeConfig;
use crate::snapshot::Image;

pub(super) struct Applier {
    pub(super) state: Arc<RwLock<KvState>>,
    pub(super) shared: Arc<Shared>,
    pub(super) inputs: Sender<Input>,
    pub(super) images: Sender<Image>,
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
                Applying::Install(meta, state) => self.install(meta, *state),
                Applying::Apply(batch) => self.apply(batch)?,
                Applying::Imaged => self.image()?,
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

    fn install(&mut self, meta: SnapshotMeta, mut restored: KvState) {
        let index = meta.index;
        for (slot, addr) in &restored.peers {
            self.shared.transport.add(*slot, *addr);
        }
        for (slot, addr) in &restored.clients {
            self.shared.route_client(*slot, *addr);
        }
        restored.changes = crate::watch::Changes::new(self.config.store.watch_buffer);
        let mut state = self.state.blocking_write();
        restored.snapshots_installed = state.snapshots_installed + 1;
        *state = restored;
        drop(state);
        if index > self.applied {
            self.applied = index;
            self.meta = meta;
        }
        self.imaged = self.imaged.max(index);
        let _ = self.inputs.send(Input::Applied(index));
    }

    /// Apply each entry past `applied` once, in log order, completing its waiter.
    fn apply(&mut self, batch: Batch) -> Result<(), RuntimeError> {
        let Batch { entries, through, meta, leading } = batch;
        for (index, term, command) in entries {
            if index <= self.applied {
                continue;
            }
            let result = self.apply_one(index, &command, leading);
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
        if self.applied.saturating_sub(self.imaged) < self.config.snapshot_entries
            || self.imaging.swap(true, Ordering::AcqRel)
        {
            return Ok(());
        }
        let image = Image::new(self.meta.clone(), &self.state.blocking_read())?;
        self.imaged = self.applied;
        let _ = self.images.send(image);
        Ok(())
    }

    fn apply_one(
        &mut self,
        index: LogIndex,
        command: &Command,
        leading: bool,
    ) -> Result<KvApplyResult, connectrpc::ConnectError> {
        // Held for one entry, so a reader waits behind one entry and never a batch.
        let applied = apply_entry(&mut self.state.blocking_write(), index, command);
        if leading {
            self.compact_history(applied.before, applied.after);
        }
        if let (Some((slot, raft_addr, client_addr)), Ok(_)) = (applied.route, &applied.result) {
            self.shared.transport.add(slot, raft_addr);
            self.shared.route_client(slot, client_addr);
        }
        applied.result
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

/// Write each image unless a newer snapshot is already on disk, then let the log drop what it
/// covers. The file lands first, so on restart it never trails the WAL.
pub(super) fn write_images(
    images: &Receiver<Image>,
    on_disk: &StdMutex<LogIndex>,
    config: &NodeConfig,
    imaging: &AtomicBool,
    inputs: &Sender<Input>,
) -> Result<(), RuntimeError> {
    while let Ok(image) = images.recv() {
        let index = image.meta.index;
        {
            let mut current = lock_std(on_disk);
            if *current < index {
                crate::snapshot::write_image(&config.snapshot_dir(), &image)?;
                *current = index;
            }
        }
        imaging.store(false, Ordering::Release);
        let _ = inputs.send(Input::Compacted(index));
    }
    Ok(())
}
