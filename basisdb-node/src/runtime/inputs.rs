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
use crate::snapshot::Incoming;

/// A caller waiting for the loop's answer.
pub(crate) type Reply<T> = oneshot::Sender<Result<T, Refusal>>;

pub(crate) enum Input {
    Propose(Command, Reply<crate::command::KvApplyResult>),
    Message(Message),
    Install(Box<Received>),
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
    /// Leadership changed before the proposal committed.
    LeadershipChanged,
    /// The entry applied and the state machine refused it.
    Applied(connectrpc::ConnectError),
}
