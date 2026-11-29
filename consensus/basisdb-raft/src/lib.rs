#![forbid(unsafe_code)]
//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(
    any(test, doctest),
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::cast_possible_truncation
    )
)]

//! Consensus drivers for BasisDB clusters.
//!
//! This crate provides a library-style Raft implementation where the consensus
//! state machine is pure (no I/O). The caller drives the state machine and
//! handles all network and storage operations.
//!
//! # Design
//!
//! The Raft node is a deterministic state machine that:
//! - Accepts inputs: ticks, received messages, proposals
//! - Produces outputs: messages to send, entries to persist, entries to apply
//! - Does NOT perform I/O (network, disk) itself
//!
//! This design enables:
//! - Deterministic simulation testing
//! - Loom-based concurrency testing
//! - Integration with any async runtime
//! - Clean separation between consensus logic and I/O

pub mod raft;

// Re-export key Raft types at crate root for convenience
pub use raft::{
    Config as ConsensusConfig, ConfigChange, ConfigChangeError, Configuration, Members, RaftNode,
    ReadOnly, SnapshotMeta, SnapshotOutcome,
};

use std::fmt;

use serde::{Deserialize, Serialize};

/// Unique identifier for a node in the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NodeId(pub u64);

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "node-{}", self.0)
    }
}

/// Index into the replicated log. Starts at 1 (index 0 is reserved).
pub type LogIndex = u64;

/// Monotonically increasing term number.
pub type Term = u64;

/// Command to be replicated and applied to the state machine.
///
/// Its bytes serialize as one base64 string, so a text encoding of a message
/// or of the log grows them by a third, not fourfold as an array of numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command(#[serde(with = "base64_bytes")] pub Vec<u8>);

mod base64_bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(D::Error::custom)
    }
}

/// A committed log entry ready to be applied to the state machine.
#[derive(Debug, Clone)]
pub struct CommittedEntry {
    /// Index in the log.
    pub index: LogIndex,
    /// Term when entry was proposed.
    pub term: Term,
    /// The command to apply.
    pub command: Command,
}

/// Configuration for a replica group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplicaConfig {
    /// All voting members of this group.
    pub voters: Vec<NodeId>,
    /// Non-voting members that receive log entries but don't vote.
    pub learners: Vec<NodeId>,
}

impl ReplicaConfig {
    /// Create a new config with the given voters.
    #[must_use]
    pub fn new(voters: Vec<NodeId>) -> Self {
        Self { voters, learners: Vec::new() }
    }

    /// Number of votes needed for quorum.
    #[must_use]
    pub fn quorum_size(&self) -> usize {
        self.voters.len() / 2 + 1
    }

    /// Check if this node is a voter.
    #[must_use]
    pub fn is_voter(&self, id: &NodeId) -> bool {
        self.voters.contains(id)
    }

    /// Check if this node is a learner.
    #[must_use]
    pub fn is_learner(&self, id: &NodeId) -> bool {
        self.learners.contains(id)
    }

    /// All nodes (voters + learners).
    pub fn all_nodes(&self) -> impl Iterator<Item = &NodeId> {
        self.voters.iter().chain(self.learners.iter())
    }
}

/// The consensus driver interface.
///
/// This trait abstracts over different consensus implementations.
/// BasisDB ships with Raft, but the interface allows clean separation
/// between consensus logic and the rest of the database.
pub trait ConsensusDriver {
    /// Propose a command for replication.
    ///
    /// Returns the log index where this command will be placed if successful.
    /// The command is not committed until it appears in `poll_committed`.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is not the leader or cannot accept proposals.
    fn propose(&mut self, cmd: Command) -> Result<LogIndex, ProposeError>;

    /// Poll for committed entries ready to be applied.
    ///
    /// Returns entries in log order. The caller must apply them to the state
    /// machine and then call `advance_applied` to acknowledge.
    fn poll_committed(&mut self) -> Vec<CommittedEntry>;

    /// Notify that entries up to and including this index have been applied.
    fn advance_applied(&mut self, index: LogIndex);

    /// Get the current leader, if known.
    fn leader(&self) -> Option<NodeId>;

    /// Check if this node is currently the leader.
    fn is_leader(&self) -> bool;

    /// Request leadership transfer to the target node.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is not the leader or transfer fails.
    fn transfer_leadership(&mut self, target: NodeId) -> Result<(), TransferError>;
}

/// Error when proposing a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposeError {
    /// This node is not the leader.
    NotLeader { leader_hint: Option<NodeId> },
    /// Too many proposals in flight.
    Throttled,
    /// Leadership is moving to another server, which takes new proposals
    /// once it leads (§3.10).
    TransferInProgress,
}

impl fmt::Display for ProposeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLeader { leader_hint: Some(id) } => write!(f, "not leader, try {id}"),
            Self::NotLeader { leader_hint: None } => write!(f, "not leader, leader unknown"),
            Self::Throttled => write!(f, "too many proposals in flight"),
            Self::TransferInProgress => write!(f, "leadership transfer in progress"),
        }
    }
}

impl std::error::Error for ProposeError {}

/// A read a leader accepted (§6.4). It is linearizable once a quorum has
/// answered its read-index round, or a later one, in the term the read began,
/// and the state machine has applied `index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadIndex {
    /// The commit index when the read began.
    pub index: LogIndex,
    /// The term the read began in.
    pub term: Term,
    /// The read-index round that confirms the read.
    pub round: u64,
}

/// Error when requesting a linearizable read index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadIndexError {
    /// This node is not the leader.
    NotLeader { leader_hint: Option<NodeId> },
    /// The leader has not committed an entry from its current term yet (§6.4 step 1).
    CurrentTermNotCommitted,
    /// A previous read-index quorum round is still pending.
    ReadInProgress { read_index: LogIndex },
}

impl fmt::Display for ReadIndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLeader { leader_hint: Some(id) } => write!(f, "not leader, try {id}"),
            Self::NotLeader { leader_hint: None } => write!(f, "not leader, leader unknown"),
            Self::CurrentTermNotCommitted => {
                write!(f, "leader has not committed an entry from its current term")
            }
            Self::ReadInProgress { read_index } => {
                write!(f, "read-index quorum round pending at index {read_index}")
            }
        }
    }
}

impl std::error::Error for ReadIndexError {}

/// Error when transferring leadership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferError {
    /// This node is not the leader.
    NotLeader,
    /// Target node is not a voter in the configuration.
    TargetNotVoter,
    /// Another transfer is pending until its target leads or it times out.
    TransferInProgress,
    /// Cannot transfer to self.
    TargetIsSelf,
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLeader => write!(f, "not leader"),
            Self::TargetNotVoter => write!(f, "target is not a voter"),
            Self::TransferInProgress => write!(f, "leadership transfer in progress"),
            Self::TargetIsSelf => write!(f, "cannot transfer to self"),
        }
    }
}

impl std::error::Error for TransferError {}

/// Error when compacting the log into a snapshot (§5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactError {
    /// The state machine has not applied the index, so a snapshot at it
    /// would not hold the entries the log discards.
    NotApplied {
        /// Requested compaction index.
        index: LogIndex,
        /// Highest index the state machine has applied.
        last_applied: LogIndex,
    },
    /// The log is already compacted through the index.
    AlreadyCompacted {
        /// Requested compaction index.
        index: LogIndex,
        /// Index the current snapshot ends at.
        snapshot_index: LogIndex,
    },
}

impl fmt::Display for CompactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotApplied { index, last_applied } => {
                write!(f, "cannot compact through {index}: only {last_applied} is applied")
            }
            Self::AlreadyCompacted { index, snapshot_index } => {
                write!(
                    f,
                    "cannot compact through {index}: already compacted through {snapshot_index}"
                )
            }
        }
    }
}

impl std::error::Error for CompactError {}
