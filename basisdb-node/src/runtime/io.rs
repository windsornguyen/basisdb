//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The runtime's four threads, and the disk and network the Ready loop drives.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use dedalus_raft::raft::{Message, Persistent};
use dedalus_raft::{LogIndex, NodeId, SnapshotMeta, Term};
use tokio::sync::oneshot;

use super::apply::{Applier, write_images};
use super::identity::lock_std;
use super::inputs::Input;
use super::ready::{Applying, Ended, Io, Ready};
use super::snapshot::SnapshotFile;
use super::{Parked, RaftRuntime, RuntimeError, Shared, Status};
use crate::incarnation::MemberId;
use crate::store::{RaftWal, Record};

/// The WAL writer, the snapshot file, the transport and the applier, as the Ready loop sees them.
struct Disk {
    records: Sender<(Record, LogIndex)>,
    shared: Arc<Shared>,
    member: MemberId,
    snapshot: Arc<SnapshotFile>,
    applies: Sender<Applying>,
}

impl Io for Disk {
    fn send(&mut self, message: Message) {
        self.shared.transport.send(self.shared.range, message);
    }

    fn send_snapshot(&mut self, to: NodeId, term: Term) {
        let path = crate::snapshot::current_path(&self.snapshot.dir);
        let from = self.member.node();
        self.shared.transport.send_snapshot(self.shared.range, to, from, term, path);
    }

    fn write(&mut self, record: Record, durable: &Persistent) {
        // A writer that failed has set `failed`, and the loop ends at its next wake.
        let _ = self.records.send((record, durable.log.last_index()));
    }

    fn land(&mut self, meta: &SnapshotMeta, file: &Path) -> Result<(), RuntimeError> {
        self.snapshot.place(file, meta.index)
    }

    fn hand(&mut self, applying: Applying) {
        // The applier outlives the loop, and an applier that failed has nothing left to apply.
        let _ = self.applies.send(applying);
    }

    fn publish(&mut self, status: Status) {
        self.shared.status.send_if_modified(|current| {
            let changed = *current != status;
            *current = status;
            changed
        });
    }
}

/// The running threads' results.
pub(super) struct Threads {
    ready: oneshot::Receiver<Result<(), RuntimeError>>,
    apply: oneshot::Receiver<Result<(), RuntimeError>>,
    wal: oneshot::Receiver<Result<(), RuntimeError>>,
    image: oneshot::Receiver<Result<(), RuntimeError>>,
}

impl Threads {
    /// Wait for every thread.
    pub(super) async fn join(self) -> Result<(), RuntimeError> {
        self.ready.await.map_err(|_| RuntimeError::WorkerPanicked)??;
        self.apply.await.map_err(|_| RuntimeError::WorkerPanicked)??;
        self.wal.await.map_err(|_| RuntimeError::WorkerPanicked)??;
        self.image.await.map_err(|_| RuntimeError::WorkerPanicked)?
    }
}

/// Start the Ready loop, the applier and the image writer on their own threads.
pub(super) fn start(runtime: &RaftRuntime, parked: Parked) -> Result<Threads, RuntimeError> {
    let Parked { node, staged, wal, inputs } = parked;
    let (applies, applying) = mpsc::channel();
    let (images, imaged) = mpsc::channel();
    let imaging = Arc::new(AtomicBool::new(false));
    let shared = runtime.shared.clone();
    let mut applier = Applier {
        state: runtime.state.clone(),
        shared: shared.clone(),
        inputs: runtime.inputs.clone(),
        images,
        config: runtime.config.clone(),
        imaging: imaging.clone(),
        imaged: runtime.snapshotted,
        applied: node.last_applied(),
        meta: node.snapshot_meta_at(node.last_applied()),
        waiters: HashMap::new(),
    };
    let (records, writes) = mpsc::channel();
    let disk = Disk {
        records,
        shared: shared.clone(),
        member: runtime.member,
        snapshot: runtime.snapshot.clone(),
        applies,
    };
    let range = shared.range;
    let ending = Arc::new(Ending(shared.clone()));
    let held = ending.clone();
    let ready = spawn(format!("raft-{range}"), move || {
        let _held = held;
        let mut ready = Ready::new(node, staged, disk);
        let ended = ready.run(&inputs, &|| shared.failed.load(Ordering::Acquire));
        match ended {
            Ok(Ended::Stopped) => {
                *lock_std(&shared.stopped) = Some(ready.staged.persistent().clone());
                Ok(())
            }
            Ok(Ended::Crashed) => Ok(()),
            Err(error) => {
                shared.failed.store(true, Ordering::Release);
                Err(error)
            }
        }
    })?;
    let failed = runtime.shared.clone();
    let held = ending.clone();
    let apply = spawn(format!("apply-{range}"), move || {
        let _held = held;
        applier.run(&applying).inspect_err(|_| failed.failed.store(true, Ordering::Release))
    })?;
    let (failed, written, held) = (runtime.shared.clone(), runtime.inputs.clone(), ending.clone());
    let wal = spawn(format!("wal-{range}"), move || {
        let _held = held;
        write_records(wal, &writes, &written)
            .inspect_err(|_| failed.failed.store(true, Ordering::Release))
    })?;
    let (snapshot, inputs) = (runtime.snapshot.clone(), runtime.inputs.clone());
    let image = spawn(format!("image-{range}"), move || {
        let _held = ending;
        write_images(&imaged, &snapshot, &imaging, &inputs)
    })?;
    Ok(Threads { ready, apply, wal, image })
}

/// Write and sync each record the Ready loop stages, in order, and report each one synced.
fn write_records(
    mut wal: RaftWal,
    records: &Receiver<(Record, LogIndex)>,
    written: &Sender<Input>,
) -> Result<(), RuntimeError> {
    while let Ok((record, index)) = records.recv() {
        wal.write(&record)?;
        let _ = written.send(Input::Written(index));
    }
    Ok(())
}

/// Marks the loop ended once the last of its threads, and the files they hold, let go of it.
struct Ending(Arc<Shared>);

impl Drop for Ending {
    fn drop(&mut self) {
        self.0.ended.send_replace(true);
    }
}

/// Run `work` on a named thread with the async runtime entered, and return its result later.
fn spawn<T: Send + 'static>(
    name: String,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<oneshot::Receiver<T>, RuntimeError> {
    let (done, result) = oneshot::channel();
    let handle = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            let _entered = handle.enter();
            let _ = done.send(work());
        })
        .map_err(RuntimeError::Spawn)?;
    Ok(result)
}
