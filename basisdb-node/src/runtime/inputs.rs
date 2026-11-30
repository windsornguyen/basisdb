//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! What async code and the other threads send the Ready loop, and how it answers.

use dedalus_raft::raft::Message;
use dedalus_raft::{
    Command, ConfigChange, ConfigChangeError, LogIndex, NodeId, ProposeError, SnapshotOutcome,
    TransferError,
};
use tokio::sync::oneshot;

use crate::command::KvState;

/// A caller waiting for the loop's answer.
pub(crate) type Reply<T> = oneshot::Sender<Result<T, Refusal>>;

pub(crate) enum Input {
    Propose(Command, Reply<crate::command::KvApplyResult>),
    Message(Message),
    /// An `InstallSnapshot` request and the state its file holds.
    Install(Message, Box<KvState>, Reply<()>),
    SnapshotReport(NodeId, SnapshotOutcome),
    ReadIndex(Reply<()>),
    /// A membership change, answered once it commits.
    Configure(ConfigChange, Reply<LogIndex>),
    /// Hand leadership away, answered once this node steps down.
    Transfer(NodeId, Reply<Option<NodeId>>),
    /// Answered once the learner holds everything committed when it was asked.
    CaughtUp(NodeId, Reply<()>),
    /// The applier has applied through this index. A level, so the highest seen wins.
    Applied(LogIndex),
    /// A synced snapshot file covers this index. A level, so the highest seen wins.
    Compacted(LogIndex),
    /// Finish the turn, then end.
    Stop,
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
    /// Leadership changed before the proposal committed.
    LeadershipChanged,
    /// The entry applied and the state machine refused it.
    Applied(connectrpc::ConnectError),
}
