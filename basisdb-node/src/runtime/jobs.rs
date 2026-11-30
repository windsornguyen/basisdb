//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The log writer and the applier. A step stages what it must persist and queues a job. The writer
//! syncs each record in step order and releases the messages that waited for it, and the applier
//! then applies what had committed. Both run outside the machine lock, as etcd's raft node keeps
//! stepping while a `Ready` is persisted and applied.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use dedalus_raft::raft::{Effects, EntryPayload, Message};
use dedalus_raft::{Command, CompactError, LogIndex, NodeId, SnapshotMeta, Term};

use super::identity::lock_std;
use super::propose::lock_waiters;
use super::{RaftMachine, RaftRuntime, RuntimeError};
use crate::command::KvState;
use crate::snapshot::Image;
use crate::store::Record;

/// What one step leaves for the writer, in this order.
pub(super) struct Job {
    record: Option<Record>,
    /// Sent once `record` and every earlier one is on disk (Figure 3.1, State; §3.8).
    messages: Vec<Message>,
    /// Followers to send the current snapshot, at `term`.
    snapshots: Vec<NodeId>,
    term: Term,
    /// The leader's last index in `term`, which counts toward commit once written (§10.2.1).
    written: Option<LogIndex>,
    applying: Applying,
    /// Its applying moves the applied index, so no later commit may reach the applier first.
    holds: bool,
}

/// What the applier does once the writer has synced the records that hold it.
pub(super) struct Applying {
    /// A received snapshot, swapped in before later entries apply.
    install: Option<(SnapshotMeta, KvState)>,
    entries: Vec<(LogIndex, Term, Command)>,
    /// The commit index the entries reach, past any trailing config or no-op entries.
    through: LogIndex,
    leading: bool,
}

impl Job {
    fn is_idle(&self, last_applied: LogIndex) -> bool {
        self.record.is_none()
            && self.messages.is_empty()
            && self.snapshots.is_empty()
            && self.applying.is_idle(last_applied)
    }
}

impl Applying {
    fn is_idle(&self, last_applied: LogIndex) -> bool {
        self.install.is_none() && self.entries.is_empty() && self.through <= last_applied
    }
}

impl RaftRuntime {
    /// Queue the effects of a step. Only a leader's own messages leave before their fsync
    /// (§10.2.1); a vote or an ack never does (Figure 3.1, State: "Updated on stable storage
    /// before responding to RPCs"; §3.8).
    pub(super) fn dispatch(
        &self,
        machine: &mut RaftMachine,
        effects: Effects,
        was_leader: bool,
    ) -> Result<(), RuntimeError> {
        self.dispatch_install(machine, effects, was_leader, None)
    }

    pub(super) fn dispatch_install(
        &self,
        machine: &mut RaftMachine,
        effects: Effects,
        was_leader: bool,
        install: Option<(SnapshotMeta, KvState)>,
    ) -> Result<(), RuntimeError> {
        if let Some(job) = self.stage_job(machine, effects, was_leader, install)? {
            self.queue_job(job);
        }
        self.progress.notify_waiters();
        Ok(())
    }

    /// Turn a step's effects into a job, sending a leader's own messages now, or `None` if
    /// nothing is left to do.
    fn stage_job(
        &self,
        machine: &mut RaftMachine,
        effects: Effects,
        was_leader: bool,
        install: Option<(SnapshotMeta, KvState)>,
    ) -> Result<Option<Job>, RuntimeError> {
        let node = &machine.node;
        let leading = node.is_leader();
        let record =
            if effects.persist { Some(machine.staged.stage(node.persistent())?) } else { None };
        let through = node.commit_index();
        // A received snapshot already holds every entry through the index it moved last_applied to.
        let from = machine.applying.max(node.last_applied());
        let entries = node
            .persistent()
            .log
            .slice(from + 1, through)
            .iter()
            .filter_map(|entry| match &entry.payload {
                EntryPayload::Command(command) => Some((entry.index, entry.term, command.clone())),
                EntryPayload::Config(_) | EntryPayload::Noop => None,
            })
            .collect();
        machine.applying = from.max(through);
        let holds = install.is_some() || through > from;
        let mut job = Job {
            record,
            messages: Vec::new(),
            snapshots: Vec::new(),
            term: node.term(),
            written: (effects.persist && leading).then(|| node.persistent().log.last_index()),
            applying: Applying { install, entries, through, leading },
            holds,
        };
        let snapshots = effects.send_snapshots.into_iter().map(|snapshot| snapshot.to);
        if was_leader && leading {
            for to in snapshots {
                self.send_snapshot(to, job.term);
            }
            for message in effects.messages {
                self.transport.send(self.range, message);
            }
        } else {
            job.snapshots = snapshots.collect();
            job.messages = effects.messages;
        }
        // The queued applies complete every waiter through the commit index.
        if was_leader && !leading {
            self.fail_waiters(through);
        }
        Ok((!job.is_idle(node.last_applied())).then_some(job))
    }

    fn queue_job(&self, job: Job) {
        if job.holds {
            self.held_by_writer.fetch_add(1, Ordering::AcqRel);
        }
        // The receiver lives as long as the runtime, and a stopped runtime has nothing left to do.
        let _ = self.jobs.send(job);
    }

    /// Sync queued records in step order and release what waited for each, until a write fails.
    /// Every job queued behind the first shares its sync, so concurrent proposals cost one fsync.
    pub(super) async fn write_log(self: Arc<Self>) -> Result<(), RuntimeError> {
        let mut jobs = self.pending_jobs.lock().await;
        while let Some(first) = jobs.recv().await {
            self.ensure_healthy()?;
            let mut group = vec![first];
            while let Ok(job) = jobs.try_recv() {
                group.push(job);
            }
            self.write_group(group).await.map_err(|error| self.fail(error))?;
        }
        Ok(())
    }

    async fn write_group(&self, mut group: Vec<Job>) -> Result<(), RuntimeError> {
        for job in &mut group {
            self.land_snapshot(&mut job.applying).await?;
        }
        let records: Vec<Record> = group.iter_mut().filter_map(|job| job.record.take()).collect();
        if !records.is_empty() {
            let wal = self.wal.clone();
            tokio::task::spawn_blocking(move || lock_std(&wal).write_all(&records))
                .await
                .map_err(|_| RuntimeError::WorkerPanicked)??;
        }
        for job in group {
            self.release(job).await?;
        }
        Ok(())
    }

    /// Figure 5.3 step 5: the snapshot file lands before the WAL record that discards the log.
    async fn land_snapshot(&self, applying: &mut Applying) -> Result<(), RuntimeError> {
        let Some(install) = applying.install.take() else {
            return Ok(());
        };
        let _file = self.snapshot_file.lock().await;
        let dir = self.config.snapshot_dir();
        let (written, install) = tokio::task::spawn_blocking(move || {
            (crate::snapshot::write(&dir, &install.0, &install.1), install)
        })
        .await
        .map_err(|_| RuntimeError::WorkerPanicked)?;
        written?;
        applying.install = Some(install);
        Ok(())
    }

    /// Send what waited for the job's sync, then queue its entries to apply.
    async fn release(&self, job: Job) -> Result<(), RuntimeError> {
        for to in job.snapshots {
            self.send_snapshot(to, job.term);
        }
        for message in job.messages {
            self.transport.send(self.range, message);
        }
        // The receiver lives as long as the runtime, and a stopped runtime has nothing left to do.
        let _ = self.applies.send(job.applying);
        if job.holds {
            self.held_by_writer.fetch_sub(1, Ordering::AcqRel);
        }
        if let Some(written) = job.written {
            let mut machine = self.machine.lock().await;
            // Within one term a leader's log only grows, so every entry through `written` is on disk.
            if machine.node.is_leader() && machine.node.term() == job.term {
                let effects = machine.node.disk_write_complete(written);
                self.release_commit(&mut machine, effects)?;
            }
        }
        Ok(())
    }

    /// Entries this write committed are on disk already, so they go straight to the applier,
    /// unless a job still queued for the writer holds earlier ones.
    fn release_commit(
        &self,
        machine: &mut RaftMachine,
        effects: Effects,
    ) -> Result<(), RuntimeError> {
        if let Some(job) = self.stage_job(machine, effects, true, None)? {
            let synced =
                job.record.is_none() && job.messages.is_empty() && job.snapshots.is_empty();
            if synced && self.held_by_writer.load(Ordering::Acquire) == 0 {
                let _ = self.applies.send(job.applying);
            } else {
                self.queue_job(job);
            }
        }
        self.progress.notify_waiters();
        Ok(())
    }

    /// Apply synced entries in log order, until applying fails.
    pub(super) async fn apply_log(self: Arc<Self>) -> Result<(), RuntimeError> {
        let mut applies = self.pending_applies.lock().await;
        while let Some(applying) = applies.recv().await {
            self.ensure_healthy()?;
            self.apply_job(applying).await.map_err(|error| self.fail(error))?;
        }
        Ok(())
    }

    async fn apply_job(&self, applying: Applying) -> Result<(), RuntimeError> {
        if let Some((_, mut restored)) = applying.install {
            let store = restored.store.clone();
            let mut state = self.state.write().await;
            restored.snapshots_installed = state.snapshots_installed + 1;
            *state = restored;
            drop(state);
            self.replace_store(store);
        }
        // Figure 3.1, All Servers: apply committed entries in log order (§3.5).
        for (index, term, command) in applying.entries {
            let result = self.apply_command(index, command, applying.leading).await?;
            if let Some(pending) = lock_waiters(&self.waiters).remove(&index) {
                pending.complete(term, result);
            }
        }
        // Config and no-op entries carry no command; advancing past them lets read_index_ready see them.
        self.machine.lock().await.node.advance(applying.through);
        self.progress.notify_waiters();
        self.snapshot().await
    }

    /// Once enough entries apply and no snapshot is being written, hand the writer an image of the
    /// applied state (§5.1.2). The image shares the store, so later entries apply while it is written.
    async fn snapshot(&self) -> Result<(), RuntimeError> {
        if self.imaging.load(Ordering::Acquire) {
            return Ok(());
        }
        let meta = {
            let machine = self.machine.lock().await;
            let applied = machine.node.last_applied();
            let compacted = machine.node.snapshot_meta().index;
            if applied.saturating_sub(compacted) < self.config.snapshot_entries {
                return Ok(());
            }
            machine.node.snapshot_meta_at(applied)
        };
        let image = Image::new(meta, &*self.state.read().await)?;
        self.imaging.store(true, Ordering::Release);
        // The receiver lives as long as the runtime, and a stopped runtime has nothing left to do.
        let _ = self.images.send(image);
        Ok(())
    }

    /// Write each image, then compact the log through it, until writing fails. The file lands
    /// first, so on restart it never trails the WAL.
    pub(super) async fn write_images(self: Arc<Self>) -> Result<(), RuntimeError> {
        let mut images = self.pending_images.lock().await;
        while let Some(image) = images.recv().await {
            self.ensure_healthy()?;
            self.write_image(image).await.map_err(|error| self.fail(error))?;
            self.imaging.store(false, Ordering::Release);
        }
        Ok(())
    }

    async fn write_image(&self, image: Image) -> Result<(), RuntimeError> {
        let _file = self.snapshot_file.lock().await;
        // A snapshot installed since the image was taken is newer, and its file must stay.
        if self.machine.lock().await.node.snapshot_meta().index >= image.meta.index {
            return Ok(());
        }
        let dir = self.config.snapshot_dir();
        let meta = tokio::task::spawn_blocking(move || {
            crate::snapshot::write_image(&dir, &image).map(|()| image.meta)
        })
        .await
        .map_err(|_| RuntimeError::WorkerPanicked)??;
        let mut machine = self.machine.lock().await;
        let was_leader = machine.node.is_leader();
        let effects = match machine.node.compact(meta.index) {
            Ok(effects) => effects,
            // A snapshot installed while this one was written covers it, and its file lands next.
            Err(CompactError::AlreadyCompacted { .. }) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        self.dispatch(&mut machine, effects, was_leader)
    }

    /// Write every queued record, then the node's own state, for a shutdown whose driver stopped.
    pub(super) async fn write_queued(&self, machine: &mut RaftMachine) -> Result<(), RuntimeError> {
        let mut jobs = self.pending_jobs.lock().await;
        let mut wal = lock_std(&self.wal);
        while let Ok(job) = jobs.try_recv() {
            if let Some((meta, state)) = &job.applying.install {
                crate::snapshot::write(&self.config.snapshot_dir(), meta, state)?;
            }
            if let Some(record) = job.record {
                wal.write(&record)?;
            }
        }
        let record = machine.staged.stage(machine.node.persistent())?;
        wal.write(&record)?;
        Ok(())
    }

    fn send_snapshot(&self, to: NodeId, term: Term) {
        let path = crate::snapshot::current_path(&self.config.snapshot_dir());
        self.transport.send_snapshot(self.range, to, self.member.node(), term, path);
    }
}
