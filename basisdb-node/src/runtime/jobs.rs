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
}

/// What the applier does once the writer has synced the records that hold it.
pub(super) struct Applying {
    /// A received snapshot, swapped in before later entries apply.
    install: Option<(SnapshotMeta, KvState)>,
    entries: Vec<(LogIndex, Command)>,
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
                EntryPayload::Command(command) => Some((entry.index, command.clone())),
                EntryPayload::Config(_) | EntryPayload::Noop => None,
            })
            .collect();
        machine.applying = from.max(through);
        let mut job = Job {
            record,
            messages: Vec::new(),
            snapshots: Vec::new(),
            term: node.term(),
            written: (effects.persist && leading).then(|| node.persistent().log.last_index()),
            applying: Applying { install, entries, through, leading },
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
        if !job.is_idle(node.last_applied()) {
            lock_std(&self.jobs).push_back(job);
            self.job_wake.notify_one();
        }
        self.progress.notify_waiters();
        Ok(())
    }

    /// Sync queued records in step order and release what waited for each, until a write fails.
    /// Every job queued behind the first shares its sync, so concurrent proposals cost one fsync.
    pub(super) async fn write_log(self: Arc<Self>) -> Result<(), RuntimeError> {
        loop {
            let group: Vec<Job> = lock_std(&self.jobs).drain(..).collect();
            if group.is_empty() {
                // A job queued since the drain left a permit, so this wait cannot miss it. A stop
                // ends only the wait: a drained group is always written, and shutdown writes the rest.
                tokio::select! {
                    () = self.job_wake.notified() => continue,
                    () = self.stopped() => return Ok(()),
                }
            }
            if self.failed() {
                return Err(RuntimeError::Failed);
            }
            self.write_group(group).await.map_err(|error| self.fail(error))?;
        }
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
        let (file, dir) = (self.snapshot_file.clone(), self.config.snapshot_dir());
        let (written, install) = tokio::task::spawn_blocking(move || {
            let mut on_disk = lock_std(&file);
            let written = crate::snapshot::write(&dir, &install.0, &install.1);
            if written.is_ok() {
                *on_disk = install.0.index;
            }
            (written, install)
        })
        .await
        .map_err(|_| RuntimeError::WorkerPanicked)?;
        written?;
        applying.install = Some(install);
        Ok(())
    }

    /// Send what waited for the job's sync, then queue its entries to apply.
    async fn release(&self, job: Job) -> Result<(), RuntimeError> {
        let applying = job.applying;
        for to in job.snapshots {
            self.send_snapshot(to, job.term);
        }
        for message in job.messages {
            self.transport.send(self.range, message);
        }
        if let Some(written) = job.written {
            let mut machine = self.machine.lock().await;
            // Within one term a leader's log only grows, so every entry through `written` is on disk.
            if machine.node.is_leader() && machine.node.term() == job.term {
                let effects = machine.node.disk_write_complete(written);
                self.dispatch(&mut machine, effects, true)?;
            }
        }
        // The receiver lives as long as the runtime, and a stopped runtime has nothing left to do.
        let _ = self.applies.send(applying);
        Ok(())
    }

    /// Apply synced entries in log order, until applying fails.
    pub(super) async fn apply_log(self: Arc<Self>) -> Result<(), RuntimeError> {
        let mut applies = super::take_rx(&self.pending_applies)?;
        loop {
            let applying = tokio::select! {
                applying = applies.recv() => applying,
                () = self.stopped() => None,
            };
            let Some(applying) = applying else {
                return Ok(());
            };
            if self.failed() {
                return Err(RuntimeError::Failed);
            }
            self.apply_job(applying).await.map_err(|error| self.fail(error))?;
        }
    }

    async fn apply_job(&self, applying: Applying) -> Result<(), RuntimeError> {
        if let Some((_, mut restored)) = applying.install {
            let mut state = self.state.write().await;
            restored.snapshots_installed = state.snapshots_installed + 1;
            *state = restored;
        }
        // Figure 3.1, All Servers: apply committed entries in log order (§3.5).
        for (index, command) in applying.entries {
            let (command, result) = self.apply_command(index, command, applying.leading).await?;
            if let Some(pending) = lock_waiters(&self.waiters).remove(&index) {
                pending.complete(&command, result);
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
        let mut images = super::take_rx(&self.pending_images)?;
        loop {
            let image = tokio::select! {
                image = images.recv() => image,
                () = self.stopped() => None,
            };
            let Some(image) = image else {
                return Ok(());
            };
            if self.failed() {
                return Err(RuntimeError::Failed);
            }
            self.write_image(image).await.map_err(|error| self.fail(error))?;
            self.imaging.store(false, Ordering::Release);
        }
    }

    async fn write_image(&self, image: Image) -> Result<(), RuntimeError> {
        let (file, dir) = (self.snapshot_file.clone(), self.config.snapshot_dir());
        let written = tokio::task::spawn_blocking(move || {
            let mut on_disk = lock_std(&file);
            // A snapshot installed since the image was taken is newer, and its file must stay.
            if *on_disk >= image.meta.index {
                return Ok(None);
            }
            crate::snapshot::write_image(&dir, &image)?;
            *on_disk = image.meta.index;
            Ok::<_, RuntimeError>(Some(image.meta))
        })
        .await
        .map_err(|_| RuntimeError::WorkerPanicked)??;
        let Some(meta) = written else {
            return Ok(());
        };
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
    pub(super) fn write_queued(&self, machine: &mut RaftMachine) -> Result<(), RuntimeError> {
        let jobs: Vec<Job> = lock_std(&self.jobs).drain(..).collect();
        let mut wal = lock_std(&self.wal);
        for job in jobs {
            if let Some((meta, state)) = &job.applying.install {
                let mut on_disk = lock_std(&self.snapshot_file);
                crate::snapshot::write(&self.config.snapshot_dir(), meta, state)?;
                *on_disk = meta.index;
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
