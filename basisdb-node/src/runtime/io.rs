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
use super::boot::Parked;
use super::identity::lock_std;
use super::inputs::Input;
use super::ready::{Applying, Ended, Io, Ready};
use super::snapshot::SnapshotFile;
use super::{RaftRuntime, RuntimeError, Shared, Status};
use crate::incarnation::MemberId;
use crate::store::{RaftWal, Record};

/// The WAL writer, the snapshot file, the transport and the applier, as the Ready loop sees them.
struct Disk {
    records: Sender<Queued>,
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
        self.shared.transport.send_snapshot(
            self.shared.range,
            to,
            from,
            term,
            path,
            self.snapshot.gc.clone(),
        );
    }

    fn write(&mut self, seq: u64, record: Record, durable: &Persistent) {
        // A writer that failed has set `failed`, and the loop ends at its next wake.
        let _ = self.records.send(Queued { seq, record, index: durable.log.last_index() });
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

impl RaftRuntime {
    /// Run the four threads, and any rejoin, until one fails or `stop` ends them.
    pub(crate) async fn run(self: Arc<Self>) -> Result<(), RuntimeError> {
        let parked = lock_std(&self.parked).take().ok_or(RuntimeError::AlreadyRunning)?;
        let threads = start(&self, parked)?;
        // A driver dropped mid-run still stops the threads, after their writes land.
        let _halt = Halt(self.clone());
        let mut ended = self.shared.ended.subscribe();
        let rejoin = async {
            tokio::select! {
                rejoined = self.clone().rejoin() => rejoined,
                _ = ended.wait_for(|ended| *ended) => Ok(()),
            }
        };
        let mut retention_ended = self.shared.ended.subscribe();
        let retention = async {
            tokio::select! {
                () = super::retention::run(&self) => (),
                _ = retention_ended.wait_for(|ended| *ended) => (),
            }
        };
        let (finished, rejoined, ()) = tokio::join!(threads.join(), rejoin, retention);
        finished?;
        rejoined
    }

    /// Stop answering peers as a crashed process would. The Ready loop ends at its next wake
    /// without persisting, and open peer streams outlive the runtime.
    #[cfg(test)]
    pub(crate) fn crash(&self) {
        self.shared.failed.store(true, Ordering::Release);
        self.shared.transport.stop();
        let _ = self.inputs.send(Input::Applied(0));
    }

    /// Resolve once every runtime thread has let go of the WAL and the snapshot file, or at
    /// once if the runtime never ran.
    pub(crate) async fn ended(&self) {
        if lock_std(&self.parked).is_some() {
            return;
        }
        let mut ended = self.shared.ended.subscribe();
        let _ = ended.wait_for(|ended| *ended).await;
    }
}

/// Stops the threads when their driver is dropped before they end.
struct Halt(Arc<RaftRuntime>);

impl Drop for Halt {
    fn drop(&mut self) {
        if !*self.0.shared.ended.borrow() {
            self.0.stop();
        }
    }
}

/// The running threads' results.
struct Threads {
    ready: oneshot::Receiver<Result<(), RuntimeError>>,
    apply: oneshot::Receiver<Result<(), RuntimeError>>,
    wal: oneshot::Receiver<Result<(), RuntimeError>>,
    image: oneshot::Receiver<Result<(), RuntimeError>>,
}

impl Threads {
    /// Wait for every thread.
    async fn join(self) -> Result<(), RuntimeError> {
        self.ready.await.map_err(|_| RuntimeError::WorkerPanicked)??;
        self.apply.await.map_err(|_| RuntimeError::WorkerPanicked)??;
        self.wal.await.map_err(|_| RuntimeError::WorkerPanicked)??;
        self.image.await.map_err(|_| RuntimeError::WorkerPanicked)?
    }
}

/// Start the Ready loop, the applier and the image writer on their own threads.
fn start(runtime: &RaftRuntime, parked: Parked) -> Result<Threads, RuntimeError> {
    let Parked { node, staged, wal, inputs, runs } = parked;
    let (applies, applying) = mpsc::channel();
    let (images, imaged) = mpsc::channel();
    let imaging = Arc::new(AtomicBool::new(false));
    let shared = runtime.shared.clone();
    let mut applier = Applier {
        executor: tokio::runtime::Handle::current(),
        runs,
        state: runtime.state.clone(),
        shared: shared.clone(),
        inputs: runtime.inputs.clone(),
        images,
        config: runtime.config.clone(),
        imaging: imaging.clone(),
        imaged: node.snapshot_meta().index,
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
        yield_to_the_loop();
        applier.run(&applying).inspect_err(|_| failed.failed.store(true, Ordering::Release))
    })?;
    let (failed, written, held) = (runtime.shared.clone(), runtime.inputs.clone(), ending.clone());
    let wal = spawn(format!("wal-{range}"), move || {
        let _held = held;
        write_records(wal, &writes, &written)
            .inspect_err(|_| failed.failed.store(true, Ordering::Release))
    })?;
    let (snapshot, inputs) = (runtime.snapshot.clone(), runtime.inputs.clone());
    let keep = runtime.config.snapshot_catch_up_entries;
    let executor = tokio::runtime::Handle::current();
    let failed = runtime.shared.clone();
    let image = spawn(format!("image-{range}"), move || {
        let _held = ending;
        yield_to_the_loop();
        write_images(&imaged, &snapshot, &imaging, &inputs, &executor, keep)
            .inspect_err(|_| failed.failed.store(true, Ordering::Release))
    })?;
    Ok(Threads { ready, apply, wal, image })
}

/// A staged record, its sequence number and the last log index it holds.
struct Queued {
    seq: u64,
    record: Record,
    index: LogIndex,
}

/// Write every record the Ready loop has queued, in order, with one sync, and report the last
/// one synced: group commit (§10.2.1).
fn write_records(
    mut wal: RaftWal,
    queue: &Receiver<Queued>,
    written: &Sender<Input>,
) -> Result<(), RuntimeError> {
    while let Ok(first) = queue.recv() {
        let (mut seq, mut index, mut records) = (first.seq, first.index, vec![first.record]);
        for queued in queue.try_iter() {
            (seq, index) = (queued.seq, queued.index);
            records.push(queued.record);
        }
        wal.write_all(&records)?;
        let _ = written.send(Input::Written(seq, index));
    }
    Ok(())
}

/// The nice value of the applier and image writer. Under load they run behind the Ready loop
/// and the WAL writer, so a busy node still ticks and heartbeats inside an election timeout.
const BACKGROUND_NICE: i32 = 5;

/// Lower the calling thread's priority. Linux keeps a nice value per thread, so `None` names
/// this thread alone. Other systems keep one per process, so they skip it.
fn yield_to_the_loop() {
    #[cfg(target_os = "linux")]
    if let Err(error) = rustix::process::setpriority_process(None, BACKGROUND_NICE) {
        tracing::warn!(%error, "could not lower a runtime thread's priority");
    }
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
