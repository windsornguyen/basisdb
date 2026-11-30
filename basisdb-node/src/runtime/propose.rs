//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Client proposals and the waiters that deliver their results.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use connectrpc::ConnectError;
use dedalus_raft::{Command, LogIndex, ProposeError};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::warn;

use super::{PROPOSAL_TIMEOUT, RaftMachine, RaftRuntime, RuntimeError, runtime_connect_error};
use crate::command::{KvApplyResult, KvCommand, KvEntry};
use crate::transport::MAX_COMMAND_BYTES;

const MAX_BATCH: usize = 256;

type Proposed = oneshot::Receiver<Result<KvApplyResult, ConnectError>>;

pub(super) struct PendingProposal {
    pub(super) id: u64,
    pub(super) command: Vec<u8>,
    pub(super) sender: oneshot::Sender<Result<KvApplyResult, ConnectError>>,
}

impl PendingProposal {
    pub(super) fn complete(self, command: &Command, result: Result<KvApplyResult, ConnectError>) {
        let result = if self.command == command.0 {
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
}

impl Drop for PendingCleanup {
    fn drop(&mut self) {
        lock_waiters(&self.waiters).retain(|_, pending| pending.id != self.id);
    }
}

impl RaftRuntime {
    /// Queue a command for the flusher and wait for its result.
    pub(crate) async fn propose(&self, command: KvCommand) -> Result<KvApplyResult, ConnectError> {
        let started = tokio::time::Instant::now();
        let (proposal_id, receiver) = self.enqueue(command)?;
        let _cleanup = PendingCleanup { waiters: self.waiters.clone(), id: proposal_id };
        match timeout(PROPOSAL_TIMEOUT, receiver).await {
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
        self.ensure_healthy().map_err(|error| runtime_connect_error(&error))?;
        let proposal_id = self
            .next_proposal_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| ConnectError::resource_exhausted("proposal id space exhausted"))?;
        let entry = KvEntry { at_ms: unix_time_ms()?, command };
        let command = serde_json::to_vec(&entry)
            .map_err(|_| ConnectError::internal("failed to encode Raft command"))?;
        // An entry no message can carry would stall replication at its index for good.
        if command.len() > MAX_COMMAND_BYTES {
            return Err(ConnectError::invalid_argument(format!(
                "the request encodes to a {}-byte log entry, over the limit of {MAX_COMMAND_BYTES} bytes",
                command.len()
            )));
        }
        let (sender, receiver) = oneshot::channel();
        lock_queue(&self.queue).push(PendingProposal { id: proposal_id, command, sender });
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

    /// Propose queued commands in batches so new ones queue behind a batch's fsync (§10.2.2).
    pub(super) async fn flush_proposals(self: Arc<Self>) -> Result<(), RuntimeError> {
        let mut stopping = self.stop.subscribe();
        loop {
            tokio::select! {
                biased;
                _ = stopping.wait_for(|stopped| *stopped) => break,
                () = self.flush.notified() => {}
            }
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
        Ok(())
    }

    fn propose_batch(
        &self,
        machine: &mut RaftMachine,
        batch: Vec<PendingProposal>,
    ) -> Result<(), RuntimeError> {
        self.ensure_healthy()?;
        let commands = batch.iter().map(|pending| Command(pending.command.clone())).collect();
        let was_leader = machine.node.is_leader();
        let (first, effects) = match machine.node.propose_batch(commands) {
            Ok(proposed) => proposed,
            Err(error) => {
                for pending in batch {
                    let _ = pending.sender.send(Err(self.propose_error(&error)));
                }
                return Ok(());
            }
        };
        lock_waiters(&self.waiters).extend((first..).zip(batch));
        self.dispatch(machine, effects, was_leader).map_err(|error| self.fail(error))
    }
}

fn lock_queue(queue: &StdMutex<Vec<PendingProposal>>) -> StdMutexGuard<'_, Vec<PendingProposal>> {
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
