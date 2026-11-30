//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The applier: one thread that applies synced entries in log order, so a batch costs one wake
//! rather than a hop to a blocking thread and back for every entry.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use connectrpc::ConnectError;
use dedalus_raft::{Command, LogIndex};
use tokio::sync::mpsc::UnboundedReceiver;

use super::identity::lock_std;
use super::jobs::Applying;
use super::propose::lock_waiters;
use super::{Applied, RaftRuntime, RuntimeError, apply_entry};
use crate::command::KvApplyResult;
use crate::snapshot::Image;

impl RaftRuntime {
    /// Apply synced entries in log order on the applier thread, until applying fails.
    pub(super) async fn apply_log(self: Arc<Self>) -> Result<(), RuntimeError> {
        let applies = lock_std(&self.pending_applies).take().ok_or(RuntimeError::ApplierStarted)?;
        let (done, finished) = tokio::sync::oneshot::channel();
        // A weak handle lets the thread end once the runtime is dropped and its sender with it.
        let runtime = Arc::downgrade(&self);
        // Routing a new peer spawns its streams on the runtime.
        let handle = tokio::runtime::Handle::current();
        std::thread::Builder::new()
            .name(format!("applier-{}", self.range))
            .spawn(move || {
                let _entered = handle.enter();
                let _ = done.send(apply_forever(&runtime, applies));
            })
            .map_err(RuntimeError::Applier)?;
        finished.await.map_err(|_| RuntimeError::WorkerPanicked)?
    }

    fn apply_job(&self, applying: Applying) -> Result<(), RuntimeError> {
        let (install, entries, through, leading) = applying.into_parts();
        if let Some((_, mut restored)) = install {
            let store = restored.store.clone();
            let mut state = self.state.blocking_write();
            restored.snapshots_installed = state.snapshots_installed + 1;
            *state = restored;
            drop(state);
            self.replace_store(store);
        }
        // Figure 3.1, All Servers: apply committed entries in log order (§3.5).
        for (index, term, command) in entries {
            let result = self.apply_command(index, &command, leading);
            if let Some(pending) = lock_waiters(&self.waiters).remove(&index) {
                pending.complete(term, result);
            }
        }
        // Config and no-op entries carry no command, and advancing past them lets read_index_ready see them.
        self.machine.blocking_lock().node.advance(through);
        self.progress.notify_waiters();
        self.snapshot()
    }

    fn apply_command(
        &self,
        index: LogIndex,
        command: &Command,
        leading: bool,
    ) -> Result<KvApplyResult, ConnectError> {
        // Held for one entry, so a reader waits behind one entry and never a whole batch.
        let applied = apply_entry(&mut self.state.blocking_write(), index, command);
        let Applied { before, after, route, result } = applied;
        if leading {
            self.compact_history(before, after);
        }
        if let (Some((slot, raft_addr, client_addr)), Ok(_)) = (route, &result) {
            self.transport.add(slot, raft_addr);
            self.route_client(slot, client_addr);
        }
        result
    }

    /// Once enough entries apply and no snapshot is being written, hand the writer an image of the
    /// applied state (§5.1.2). The image shares the store, so later entries apply while it is written.
    fn snapshot(&self) -> Result<(), RuntimeError> {
        if self.imaging.load(Ordering::Acquire) {
            return Ok(());
        }
        let meta = {
            let machine = self.machine.blocking_lock();
            let applied = machine.node.last_applied();
            let compacted = machine.node.snapshot_meta().index;
            if applied.saturating_sub(compacted) < self.config.snapshot_entries {
                return Ok(());
            }
            machine.node.snapshot_meta_at(applied)
        };
        let image = Image::new(meta, &self.state.blocking_read())?;
        self.imaging.store(true, Ordering::Release);
        // The receiver lives as long as the runtime, and a stopped runtime has nothing left to do.
        let _ = self.images.send(image);
        Ok(())
    }
}

fn apply_forever(
    runtime: &Weak<RaftRuntime>,
    mut applies: UnboundedReceiver<Applying>,
) -> Result<(), RuntimeError> {
    while let Some(applying) = applies.blocking_recv() {
        let Some(runtime) = runtime.upgrade() else { return Ok(()) };
        if runtime.failed() {
            return Err(RuntimeError::Failed);
        }
        runtime.apply_job(applying).map_err(|error| runtime.fail(error))?;
    }
    Ok(())
}
