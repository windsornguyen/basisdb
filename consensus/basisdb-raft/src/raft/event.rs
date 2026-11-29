//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Events and effects for the Raft automaton.
//!
//! The Raft state machine is driven by events and produces effects:
//! `step : (State, Event) → (State', Effects)`
//!
//! Events are inputs from the environment (messages, timeouts).
//! Effects are outputs to the environment (send messages, persist, commit).

use serde::{Deserialize, Serialize};

use crate::{LogIndex, NodeId, Term};

use super::log::Entry;
use super::membership::Configuration;

/// An input event to the Raft automaton.
#[derive(Debug, Clone)]
pub enum Event {
    /// A tick of logical time. Caller should inject this when deadline expires.
    Tick,
    /// A message received from another node.
    Message(Message),
    /// Disk write completed up to this index (§10.2.1 parallel disk write).
    ///
    /// When `Config::parallel_disk_write` is enabled, the IO layer should:
    /// 1. Persist entries and send messages in parallel
    /// 2. After disk write completes, inject this event with the last written index
    ///
    /// This updates the leader's own `match_index`, potentially allowing commit.
    DiskWriteComplete(LogIndex),
}

/// A message from one node to another.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub from: NodeId,
    pub to: NodeId,
    pub term: Term,
    pub payload: Payload,
}

/// Message payload variants.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Payload {
    /// `PreVote` RPC (§9.6) - checks if election would succeed without incrementing term.
    PreVoteRequest(PreVoteRequest),
    /// `PreVote` response
    PreVoteResponse(PreVoteResponse),
    /// `RequestVote` RPC (§3.4, Figure 3.1)
    VoteRequest(VoteRequest),
    /// `RequestVote` response
    VoteResponse(VoteResponse),
    /// `AppendEntries` RPC (§3.5, Figure 3.1)
    AppendRequest(AppendRequest),
    /// `AppendEntries` response
    AppendResponse(AppendResponse),
    /// `InstallSnapshot` RPC (Figure 5.3) - sent when follower is too far behind.
    InstallSnapshotRequest(InstallSnapshotRequest),
    /// `InstallSnapshot` response
    InstallSnapshotResponse(InstallSnapshotResponse),
    /// Leader contact for a follower in snapshot state, which gets no appends
    /// until its transfer ends, as etcd's `MsgHeartbeat`. It carries the
    /// leader's commit index capped at the follower's match index.
    Heartbeat { commit: LogIndex },
    /// Heartbeat response, which counts the follower active for check-quorum.
    HeartbeatResponse,
    /// Read-index heartbeat request (§6.4).
    ReadIndexRequest(ReadIndexRequest),
    /// Read-index heartbeat response (§6.4).
    ReadIndexResponse(ReadIndexResponse),
    /// Leadership transfer: target should start election immediately (§3.10)
    TimeoutNow,
}

/// `PreVote` request (§9.6).
///
/// Like `VoteRequest` but doesn't increment the sender's term. Used to check
/// if an election would succeed before disrupting the cluster.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PreVoteRequest {
    /// The term the candidate would use if elected.
    pub next_term: Term,
    pub last_log_index: LogIndex,
    pub last_log_term: Term,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PreVoteResponse {
    /// The responder's current term.
    pub term: Term,
    /// Whether the pre-vote was granted.
    pub granted: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct VoteRequest {
    pub last_log_index: LogIndex,
    pub last_log_term: Term,
    /// The candidate campaigns on the leader's `TimeoutNow` (§3.10), so
    /// voters that heard from that leader recently still vote.
    pub transfer: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct VoteResponse {
    pub granted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppendRequest {
    pub prev_log_index: LogIndex,
    pub prev_log_term: Term,
    pub entries: Vec<Entry>,
    pub leader_commit: LogIndex,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AppendResponse {
    pub success: bool,
    pub last_log_index: LogIndex,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ReadIndexRequest {
    pub id: u64,
    pub read_index: LogIndex,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ReadIndexResponse {
    pub id: u64,
    pub read_index: LogIndex,
}

/// `InstallSnapshot` request (Figure 5.3).
///
/// Sent by the leader when a follower is too far behind and needs the snapshot
/// rather than log entries (Figure 5.3: "Leaders resort to sending a snapshot
/// only when they have already discarded the next log entry needed to
/// replicate entries to the follower with `AppendEntries`").
///
/// This message carries metadata only — actual snapshot data transfer is
/// handled by the I/O layer. The full RPC in Figure 5.3 includes `offset`,
/// `data[]`, and `done` fields for chunked transfer; we delegate that to I/O.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallSnapshotRequest {
    pub meta: SnapshotMeta,
}

/// What a snapshot covers (§5.1, Figure 5.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    /// Index of the last entry included in the snapshot (`lastIndex`).
    pub index: LogIndex,
    /// Term of the last entry included in the snapshot (`lastTerm`).
    pub term: Term,
    /// Latest configuration as of `index` (`lastConfig`).
    pub configuration: Configuration,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct InstallSnapshotResponse {
    /// True if the snapshot was accepted.
    /// Per Figure 5.3 step 5, the follower saves a snapshot whose `lastIndex`
    /// is larger than its latest snapshot's.
    pub success: bool,
    /// Index of the last entry included in the accepted snapshot.
    pub last_included_index: LogIndex,
}

/// Effects produced by a step of the automaton.
///
/// The caller is responsible for:
/// 1. Persisting state if `persist` is true (before sending messages)
/// 2. Sending messages to the network
/// 3. Applying committed entries to the state machine
/// 4. Handling snapshot requests
#[derive(Debug, Default)]
pub struct Effects {
    /// Whether persistent state changed and must be written to disk.
    pub persist: bool,
    /// Messages to send to other nodes.
    pub messages: Vec<Message>,
    /// Snapshot to send to a follower (leader only).
    /// The I/O layer should transfer the snapshot data and then send
    /// an `InstallSnapshotRequest` to the follower.
    pub send_snapshots: Vec<SendSnapshot>,
    /// A snapshot this follower accepted: the I/O layer replaces the state
    /// machine with the snapshot data before applying later entries.
    pub install_snapshot: Option<SnapshotMeta>,
}

/// Request to send a snapshot to a slow follower. The I/O layer answers it
/// with `RaftNode::report_snapshot` once the transfer ends either way.
#[derive(Debug, Clone)]
pub struct SendSnapshot {
    /// The follower that needs the snapshot.
    pub to: NodeId,
    pub meta: SnapshotMeta,
}

/// How a snapshot transfer the leader asked for ended, as etcd's `ReportSnapshot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotOutcome {
    /// The follower received all of it.
    Delivered,
    /// The transfer failed; the leader sends the snapshot again.
    Failed,
}

impl Effects {
    pub fn none() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_persist(mut self) -> Self {
        self.persist = true;
        self
    }

    #[must_use]
    pub fn with_message(mut self, msg: Message) -> Self {
        self.messages.push(msg);
        self
    }

    #[must_use]
    pub fn with_messages(mut self, msgs: impl IntoIterator<Item = Message>) -> Self {
        self.messages.extend(msgs);
        self
    }

    #[must_use]
    pub fn with_send_snapshot(mut self, snapshot: SendSnapshot) -> Self {
        self.send_snapshots.push(snapshot);
        self
    }

    #[must_use]
    pub fn with_install_snapshot(mut self, meta: SnapshotMeta) -> Self {
        self.install_snapshot = Some(meta);
        self
    }

    #[must_use]
    pub fn merge(mut self, other: Effects) -> Self {
        self.persist |= other.persist;
        self.messages.extend(other.messages);
        self.send_snapshots.extend(other.send_snapshots);
        self.install_snapshot = other.install_snapshot.or(self.install_snapshot);
        self
    }
}
