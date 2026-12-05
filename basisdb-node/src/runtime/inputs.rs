//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! What async code and the other threads send the Ready loop, and how it answers.

use std::sync::{Arc, Mutex as StdMutex};

use dedalus_raft::raft::Message;
use dedalus_raft::{
    Command, ConfigChange, ConfigChangeError, LogIndex, NodeId, ProposeError, SnapshotOutcome,
    Term, TransferError,
};
use tokio::sync::oneshot;

use super::identity::lock_std;
use crate::command::KvState;
use crate::snapshot::Incoming;

/// A caller waiting for the loop's answer.
pub(crate) type Reply<T> = oneshot::Sender<Result<T, Refusal>>;
type LogPosition = (Term, LogIndex);
type TicketWait = Result<Option<LogPosition>, oneshot::Receiver<Option<LogPosition>>>;

/// Tracks whether a proposal entered the leader's Raft log, so an unavailable
/// error attaches `ProposalPending` if and only if the entry reached a log.
#[derive(Clone)]
pub(crate) struct ProposalTicket {
    state: Arc<StdMutex<TicketState>>,
}

enum TicketState {
    Queued,
    Claimed(Option<oneshot::Sender<Option<(Term, LogIndex)>>>),
    Appended(Term, LogIndex),
    Cancelled,
}

impl ProposalTicket {
    pub(crate) fn new() -> Self {
        Self { state: Arc::new(StdMutex::new(TicketState::Queued)) }
    }

    /// Claim the ticket before `propose_batch`, returning false if the caller
    /// already gave up before the entry could enter the log.
    pub(crate) fn claim(&self) -> bool {
        let mut state = lock_std(&self.state);
        if matches!(*state, TicketState::Queued) {
            *state = TicketState::Claimed(None);
            true
        } else {
            false
        }
    }

    /// Record the log position assigned by `propose_batch`.
    pub(crate) fn record_appended(&self, term: Term, index: LogIndex) {
        let previous =
            std::mem::replace(&mut *lock_std(&self.state), TicketState::Appended(term, index));
        if let TicketState::Claimed(Some(waiter)) = previous {
            let _ = waiter.send(Some((term, index)));
        }
    }

    /// Record that `propose_batch` refused the proposal before appending it.
    pub(crate) fn record_refused(&self) {
        let previous = std::mem::replace(&mut *lock_std(&self.state), TicketState::Cancelled);
        if let TicketState::Claimed(Some(waiter)) = previous {
            let _ = waiter.send(None);
        }
    }

    /// Cancel an unqueued proposal or return the log position if it was appended.
    pub(crate) async fn take_appended(&self) -> Option<(Term, LogIndex)> {
        match self.cancel_or_wait() {
            Ok(position) => position,
            Err(waiter) => waiter.await.ok().flatten(),
        }
    }

    fn cancel_or_wait(&self) -> TicketWait {
        let mut state = lock_std(&self.state);
        match &mut *state {
            TicketState::Appended(term, index) => Ok(Some((*term, *index))),
            TicketState::Queued => {
                *state = TicketState::Cancelled;
                Ok(None)
            }
            TicketState::Cancelled => Ok(None),
            TicketState::Claimed(slot) => {
                let (tx, rx) = oneshot::channel();
                *slot = Some(tx);
                Err(rx)
            }
        }
    }
}

/// The linearizable Raft fate of a proposal at `(term, index)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProposalVerdict {
    Pending,
    Committed,
    Superseded,
    Compacted { snapshot_index: LogIndex, snapshot_term: Term },
}

pub(crate) enum Input {
    Propose(Command, Reply<crate::command::KvApplyResult>, Option<ProposalTicket>),
    Message(Message),
    Install(Box<Received>),
    SnapshotReport(NodeId, SnapshotOutcome),
    ReadIndex(Reply<()>),
    ProposalStatus(Term, LogIndex, Reply<ProposalVerdict>),
    /// A membership change, answered once it commits.
    Configure(ConfigChange, Reply<LogIndex>),
    /// Hand leadership away, answered once this node steps down.
    Transfer(NodeId, Reply<Option<NodeId>>),
    /// Answered once the learner holds everything committed when it was asked.
    CaughtUp(NodeId, Reply<()>),
    /// The applier has applied through this index. A level, so the highest seen wins.
    Applied(LogIndex),
    /// The log may drop entries through this index, which a synced snapshot file covers. A level,
    /// so the highest seen wins.
    Compacted(LogIndex),
    RunWritten(
        dedalus_raft::SnapshotMeta,
        Box<Result<basisdb_storage::WrittenFlush, basisdb_storage::Error>>,
    ),
    RunsCompacted(
        dedalus_raft::SnapshotMeta,
        Box<Result<basisdb_storage::Compacted, basisdb_storage::Error>>,
    ),
    /// The WAL writer synced every record through this sequence number, ending at this index.
    Written(u64, LogIndex),
    /// Finish the turn, then end.
    Stop,
}

/// A snapshot a peer streamed into `file`, the `InstallSnapshot` request that announced it and
/// the state it holds.
pub(crate) struct Received {
    pub(crate) message: Message,
    pub(crate) state: KvState,
    pub(crate) file: Incoming,
}

/// Why the loop refused a request, turned into a client error by the caller.
#[derive(Debug)]
pub(crate) enum Refusal {
    NotLeader(Option<NodeId>),
    Propose(ProposeError),
    ConfigChange(ConfigChangeError),
    Transfer(TransferError),
    /// The proposal's index applied another entry, written by a newer leader.
    Superseded,
    /// Leadership changed after the proposal was appended at `(term, index)`.
    LeadershipChanged {
        term: Term,
        index: LogIndex,
    },
    /// The entry applied and the state machine refused it.
    Applied(connectrpc::ConnectError),
}
