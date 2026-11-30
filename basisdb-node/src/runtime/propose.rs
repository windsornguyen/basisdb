//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Client proposals and the waiters that deliver their results.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use connectrpc::ConnectError;
use dedalus_raft::{Command, LogIndex, ProposeError, Term};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::warn;

use super::{PROPOSAL_TIMEOUT, RaftMachine, RaftRuntime, RuntimeError, runtime_connect_error};
use crate::command::{KvApplyResult, KvCommand, KvEntry};
use crate::transport::MAX_COMMAND_BYTES;

const MAX_BATCH: usize = 256;

type Sender = oneshot::Sender<Result<KvApplyResult, ConnectError>>;
type Proposed = oneshot::Receiver<Result<KvApplyResult, ConnectError>>;

/// An encoded command waiting for the flusher to propose it.
pub(super) struct Queued {
    id: u64,
    command: Vec<u8>,
    sender: Sender,
}

/// The caller of a proposal at one log index, and the term it was proposed in.
pub(super) struct PendingProposal {
    pub(super) id: u64,
    pub(super) term: Term,
    pub(super) sender: Sender,
}

impl PendingProposal {
    /// The entry that applied at this index is this proposal only if it carries the same term
    /// (§3.6.2 Leader Append-Only and §3.5 Log Matching).
    pub(super) fn complete(self, term: Term, result: Result<KvApplyResult, ConnectError>) {
        let result = if self.term == term {
            result
        } else {
            Err(ConnectError::aborted("Raft proposal was superseded"))
        };
        let _ = self.sender.send(result);
    }
}

/// Removes a proposal's waiter if its caller gives up before Raft applies it.
struct PendingCleanup {
    waiters: Arc<StdMutex<HashMap<LogIndex, PendingProposal>>>,
    id: u64,
    /// Cleared once the result arrives, since whoever sent it already removed the waiter.
    armed: bool,
}

impl Drop for PendingCleanup {
    fn drop(&mut self) {
        if self.armed {
            lock_waiters(&self.waiters).retain(|_, pending| pending.id != self.id);
        }
    }
}

impl RaftRuntime {
    /// Queue a command for the flusher and wait for its result.
    pub(crate) async fn propose(&self, command: KvCommand) -> Result<KvApplyResult, ConnectError> {
        let started = tokio::time::Instant::now();
        let (proposal_id, receiver) = self.enqueue(command)?;
        let mut cleanup =
            PendingCleanup { waiters: self.waiters.clone(), id: proposal_id, armed: true };
        let received = timeout(PROPOSAL_TIMEOUT, receiver).await;
        cleanup.armed = received.is_err();
        match received {
            Ok(Ok(result)) => {
                self.proposals.observe(started.elapsed().as_secs_f64());
                result
            }
            Ok(Err(_)) => Err(ConnectError::aborted("Raft proposal was dropped")),
            Err(_) => Err(ConnectError::unavailable("Raft proposal timed out")),
        }
    }

    /// A deposed leader cannot say when, or whether, its proposals past `committed` apply, so their
    /// callers retry now.
    pub(super) fn fail_waiters(&self, committed: LogIndex) {
        for (_, pending) in lock_waiters(&self.waiters).extract_if(|index, _| *index > committed) {
            let _ =
                pending.sender.send(Err(ConnectError::unavailable("leadership changed; retry")));
        }
    }

    /// Queue a command for the flusher without waiting for it.
    pub(super) fn enqueue(&self, command: KvCommand) -> Result<(u64, Proposed), ConnectError> {
        if self.failed() {
            return Err(runtime_connect_error(&RuntimeError::Failed));
        }
        let proposal_id = self
            .next_proposal_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| ConnectError::resource_exhausted("proposal id space exhausted"))?;
        let entry = KvEntry { at_ms: unix_time_ms()?, command };
        let command = postcard::to_stdvec(&entry)
            .map_err(|_| ConnectError::internal("failed to encode Raft command"))?;
        // An entry no message can carry would stall replication at its index for good.
        if command.len() > MAX_COMMAND_BYTES {
            return Err(ConnectError::invalid_argument(format!(
                "the request encodes to a {}-byte log entry, over the limit of {MAX_COMMAND_BYTES} bytes",
                command.len()
            )));
        }
        let (sender, receiver) = oneshot::channel();
        lock_queue(&self.queue).push(Queued { id: proposal_id, command, sender });
        self.flush.notify_one();
        Ok((proposal_id, receiver))
    }

    /// Each time the store's revision passes a multiple of a tenth of
    /// `retain_versions`, propose discarding the history older than
    /// `retain_versions`. Compaction is a log entry, so every replica
    /// discards the same history at the same index, and it writes no key,
    /// so it never triggers another.
    pub(super) fn compact_history(&self, before: LogIndex, after: LogIndex) {
        let retain = self.config.store.retain_versions;
        let every = (retain / 10).max(1);
        let below = after.saturating_sub(retain);
        if below == 0 || before / every == after / every {
            return;
        }
        // Nothing waits for the result: a refused or lost compaction is retried at the next tenth.
        if let Err(error) = self.enqueue(KvCommand::Compact { below }) {
            warn!(%error, below, "could not propose compaction");
        }
    }

    /// Propose queued commands in batches; new ones queue behind a batch's fsync (§10.2.2).
    pub(super) async fn flush_proposals(self: Arc<Self>) -> Result<(), RuntimeError> {
        loop {
            self.flush.notified().await;
            let mut machine = self.machine.lock().await;
            loop {
                let batch = {
                    let mut queue = lock_queue(&self.queue);
                    let len = queue.len().min(MAX_BATCH);
                    queue.drain(..len).collect::<Vec<_>>()
                };
                if batch.is_empty() {
                    break;
                }
                self.propose_batch(&mut machine, batch)?;
            }
        }
    }

    fn propose_batch(
        &self,
        machine: &mut RaftMachine,
        batch: Vec<Queued>,
    ) -> Result<(), RuntimeError> {
        if self.failed() {
            return Err(RuntimeError::Failed);
        }
        let (commands, callers): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .map(|queued| (Command(queued.command), (queued.id, queued.sender)))
            .unzip();
        let was_leader = machine.node.is_leader();
        let (first, effects) = match machine.node.propose_batch(commands) {
            Ok(proposed) => proposed,
            Err(error) => {
                for (_, sender) in callers {
                    let _ = sender.send(Err(self.propose_error(&error)));
                }
                return Ok(());
            }
        };
        let term = machine.node.term();
        let pending = callers.into_iter().map(|(id, sender)| PendingProposal { id, term, sender });
        lock_waiters(&self.waiters).extend((first..).zip(pending));
        self.dispatch(machine, effects, was_leader).map_err(|error| self.fail(error))
    }
}

fn lock_queue(queue: &StdMutex<Vec<Queued>>) -> StdMutexGuard<'_, Vec<Queued>> {
    match queue.lock() {
        Ok(queue) => queue,
        Err(_poisoned) => std::process::abort(),
    }
}

// Session expiry runs on the time the leader stamps into each entry, never a replica's own clock
// (§6.3: "the leader augments each command that it appends to the Raft log with its current time").
#[expect(clippy::disallowed_types, reason = "the leader stamps proposals with wall-clock time")]
fn unix_time_ms() -> Result<u64, ConnectError> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| ConnectError::internal("system clock is before the Unix epoch"))?;
    u64::try_from(elapsed.as_millis())
        .map_err(|_| ConnectError::internal("system clock is past the u64 millisecond range"))
}

pub(super) fn lock_waiters(
    waiters: &StdMutex<HashMap<LogIndex, PendingProposal>>,
) -> StdMutexGuard<'_, HashMap<LogIndex, PendingProposal>> {
    match waiters.lock() {
        Ok(waiters) => waiters,
        Err(_poisoned) => std::process::abort(),
    }
}

impl RaftRuntime {
    fn propose_error(&self, error: &ProposeError) -> ConnectError {
        match error {
            ProposeError::NotLeader { leader_hint } => self.not_leader(*leader_hint),
            ProposeError::Throttled => ConnectError::resource_exhausted("too many Raft proposals"),
            ProposeError::TransferInProgress => ConnectError::aborted(error.to_string()),
        }
    }
}
