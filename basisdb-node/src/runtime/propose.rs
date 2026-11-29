//! Client proposals and the waiters that deliver their results.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use basisdb_raft::{Command, LogIndex, ProposeError};
use connectrpc::ConnectError;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::{PROPOSAL_TIMEOUT, RaftRuntime, not_leader, runtime_connect_error};
use crate::command::{KvApplyResult, KvCommand, KvEntry};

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

struct PendingCleanup {
    waiters: Arc<StdMutex<HashMap<LogIndex, PendingProposal>>>,
    index: LogIndex,
    id: u64,
    armed: bool,
}

impl PendingCleanup {
    fn finish(mut self) {
        remove_pending(&self.waiters, self.index, self.id);
        self.armed = false;
    }
}

impl Drop for PendingCleanup {
    fn drop(&mut self) {
        if self.armed {
            remove_pending(&self.waiters, self.index, self.id);
        }
    }
}

impl RaftRuntime {
    pub(crate) async fn propose(&self, command: KvCommand) -> Result<KvApplyResult, ConnectError> {
        self.ensure_healthy().map_err(|error| runtime_connect_error(&error))?;
        let proposal_id = self
            .next_proposal_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| ConnectError::resource_exhausted("proposal id space exhausted"))?;
        let entry = KvEntry { at_ms: unix_time_ms()?, command };
        let bytes = serde_json::to_vec(&entry)
            .map_err(|_| ConnectError::internal("failed to encode Raft command"))?;
        let (receiver, cleanup) = {
            let mut machine = self.machine.lock().await;
            let (index, effects) = machine
                .node
                .propose(Command(bytes.clone()))
                .map_err(|error| propose_error(&error))?;
            let (sender, receiver) = oneshot::channel();
            lock_waiters(&self.waiters)
                .insert(index, PendingProposal { id: proposal_id, command: bytes, sender });
            let cleanup = PendingCleanup {
                waiters: self.waiters.clone(),
                index,
                id: proposal_id,
                armed: true,
            };
            if let Err(error) = self.handle_effects(&mut machine, effects).await {
                cleanup.finish();
                let error = self.fail(error);
                return Err(runtime_connect_error(&error));
            }
            (receiver, cleanup)
        };

        let result = match timeout(PROPOSAL_TIMEOUT, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ConnectError::aborted("Raft proposal was dropped")),
            Err(_) => Err(ConnectError::unavailable("Raft proposal timed out")),
        };
        cleanup.finish();
        result
    }
}

// Session expiry runs on the time the leader stamps into each entry, never a replica's own clock.
#[expect(clippy::disallowed_types, reason = "the leader stamps proposals with wall-clock time")]
fn unix_time_ms() -> Result<u64, ConnectError> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| ConnectError::internal("system clock is before the Unix epoch"))?;
    u64::try_from(elapsed.as_millis())
        .map_err(|_| ConnectError::internal("system clock is past the u64 millisecond range"))
}

fn remove_pending(
    waiters: &StdMutex<HashMap<LogIndex, PendingProposal>>,
    index: LogIndex,
    id: u64,
) {
    let mut waiters = lock_waiters(waiters);
    if waiters.get(&index).is_some_and(|pending| pending.id == id) {
        waiters.remove(&index);
    }
}

pub(super) fn lock_waiters(
    waiters: &StdMutex<HashMap<LogIndex, PendingProposal>>,
) -> StdMutexGuard<'_, HashMap<LogIndex, PendingProposal>> {
    match waiters.lock() {
        Ok(waiters) => waiters,
        Err(_poisoned) => std::process::abort(),
    }
}

fn propose_error(error: &ProposeError) -> ConnectError {
    match error {
        ProposeError::NotLeader { leader_hint } => not_leader(*leader_hint),
        ProposeError::Throttled => ConnectError::resource_exhausted("too many Raft proposals"),
        ProposeError::TransferInProgress => ConnectError::aborted(error.to_string()),
    }
}
