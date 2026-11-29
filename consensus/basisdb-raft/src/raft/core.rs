//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Core shared state for all Raft roles.
//!
//! The Core holds the "mathematical" Raft state that all invariants
//! are predicates over: term, `voted_for`, log, `commit_index`, config.
//!
//! Safety properties (term monotonicity, log matching, leader completeness,
//! state machine safety) are all about Core, independent of role.

use serde::{Deserialize, Serialize};

use crate::{Command, LogIndex, NodeId, Term};

use super::event::SnapshotMeta;
use super::log::Log;
use super::membership::Configuration;

/// How a leader confirms it still leads before serving a read (§6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadOnly {
    /// A quorum confirms leadership after each read begins.
    #[default]
    Safe,
    /// A quorum's confirmation grants a lease to serve reads without one,
    /// which holds only while clocks drift within the bound the lease
    /// assumes (§6.4.1).
    LeaseBased,
}

/// Static configuration for a Raft node.
///
/// # Timing Requirements (§3.9)
///
/// Raft requires: `broadcastTime ≪ electionTimeout ≪ MTBF`
///
/// Where:
/// - `broadcastTime`: RTT + disk persist (~0.5–20ms per §3.9)
/// - `electionTimeout`: when followers start elections
/// - `MTBF`: mean time between server failures (months)
///
/// The dissertation recommends (§9.4):
/// - Election timeout: 150–300ms ("conservative election timeout")
/// - Heartbeat interval: ½ × minimum election timeout (the LAN benchmark's)
/// - Election randomness: 5 ms already helps; a 50 ms range bounded the
///   worst case at 513 ms
///
/// Default values assume 1 tick = 1ms. Adjust if your tick rate differs.
// Each flag toggles an independent dissertation feature or optimization.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub struct Config {
    /// This node's identity.
    pub id: NodeId,
    /// Election timeout range in ticks: [min, max).
    ///
    /// Per §3.9: "likely to be somewhere between 10–500 ms"
    /// Per §9.4: "We recommend using a conservative election timeout such as
    /// 150–300 ms"
    pub election_timeout: (u64, u64),
    /// Heartbeat interval in ticks.
    ///
    /// Per the §9.4 benchmark: "its heartbeat interval, which was half of the
    /// minimum election timeout"
    pub heartbeat_interval: u64,
    /// Max entries per `AppendEntries` message.
    pub max_entries_per_msg: u64,
    /// Max command bytes per `AppendEntries` message; a message always
    /// carries at least one entry (§10.2.2 batching; `LogCabin` caps one at a
    /// megabyte).
    pub max_bytes_per_msg: u64,
    /// Max unacknowledged appends in flight to one follower (§10.2.2).
    pub max_inflight_msgs: usize,
    /// Max uncommitted log entries accepted by a leader.
    pub max_uncommitted_entries: u64,
    /// Max command bytes across uncommitted log entries.
    pub max_uncommitted_bytes: u64,
    /// Enable `PreVote` protocol (§9.6; §4.2.3 shows it alone does not stop
    /// disruptive servers).
    ///
    /// When enabled, nodes send a "pre-vote" request before starting a real
    /// election. This prevents partitioned nodes from incrementing their term
    /// and disrupting the cluster when they rejoin.
    pub prevote: bool,
    /// Enable parallel disk write optimization (§10.2.1).
    ///
    /// When enabled, the leader can send `AppendEntries` to followers while its
    /// own disk write is in progress. The IO layer should signal completion
    /// via `Event::DiskWriteComplete`. This removes a disk write from the
    /// critical path, reducing latency.
    ///
    /// Safety: An entry can be committed before the leader writes it to disk,
    /// as long as a majority of followers have written it.
    pub parallel_disk_write: bool,
    /// Enable pipelining optimization (§10.2.2).
    ///
    /// When enabled, a follower whose log matches the leader's is sent up to
    /// `max_inflight_msgs` appends without waiting for acknowledgment, and
    /// `next_index` advances as each is sent. When disabled, the leader waits
    /// for each append's acknowledgment before sending the next.
    ///
    /// On rejection, `next_index` falls back to the follower's hint, never
    /// below `match_index + 1`, and the follower is probed again.
    pub pipelining: bool,
    /// Step down as leader when an election timeout passes without hearing
    /// from a quorum (§6.2, Figure 6.1 Rules for Leaders), so a partitioned
    /// leader stops claiming the role.
    pub check_quorum: bool,
    /// How reads confirm leadership; leases are off by default.
    pub read_only: ReadOnly,
}

impl Config {
    /// Create a new config with dissertation-recommended defaults.
    ///
    /// Assumes 1 tick = 1ms. Values from Ongaro's dissertation:
    /// - Election timeout: 150–300ms (§9.4)
    /// - Heartbeat interval: 75ms (half of min election timeout, §9.4)
    /// - `PreVote`: enabled by default (§9.6)
    /// - Parallel disk write: enabled by default (§10.2.1)
    /// - Pipelining: enabled by default (§10.2.2)
    pub fn new(id: NodeId) -> Self {
        Self {
            id,
            election_timeout: (150, 300),
            heartbeat_interval: 75,
            max_entries_per_msg: 100,
            max_bytes_per_msg: 1024 * 1024,
            max_inflight_msgs: 64,
            max_uncommitted_entries: 1024,
            max_uncommitted_bytes: 64 * 1024 * 1024,
            prevote: true,
            parallel_disk_write: true,
            pipelining: true,
            check_quorum: true,
            read_only: ReadOnly::Safe,
        }
    }

    /// Set election timeout range.
    #[must_use]
    pub fn with_election_timeout(mut self, min: u64, max: u64) -> Self {
        self.election_timeout = (min, max);
        self
    }

    /// Set heartbeat interval.
    #[must_use]
    pub fn with_heartbeat_interval(mut self, interval: u64) -> Self {
        self.heartbeat_interval = interval;
        self
    }

    /// Enable or disable `PreVote` (§9.6).
    #[must_use]
    pub fn with_prevote(mut self, enabled: bool) -> Self {
        self.prevote = enabled;
        self
    }

    /// Enable or disable check-quorum leader step-down (§6.2).
    #[must_use]
    pub fn with_check_quorum(mut self, enabled: bool) -> Self {
        self.check_quorum = enabled;
        self
    }

    /// Choose how reads confirm leadership (§6.4).
    #[must_use]
    pub fn with_read_only(mut self, read_only: ReadOnly) -> Self {
        self.read_only = read_only;
        self
    }

    /// Enable or disable parallel disk write optimization (§10.2.1).
    #[must_use]
    pub fn with_parallel_disk_write(mut self, enabled: bool) -> Self {
        self.parallel_disk_write = enabled;
        self
    }

    /// Enable or disable pipelining optimization (§10.2.2).
    #[must_use]
    pub fn with_pipelining(mut self, enabled: bool) -> Self {
        self.pipelining = enabled;
        self
    }
}

impl Default for Config {
    /// Default config with placeholder NodeId(0).
    /// Should be properly initialized before use.
    fn default() -> Self {
        Self::new(NodeId(0))
    }
}

/// State that must be persisted to stable storage before responding to RPCs.
///
/// Figure 3.1, State: `currentTerm`, `votedFor` and `log[]` are "Updated on
/// stable storage before responding to RPCs"; §3.8 gives the reasons.
/// Additionally, we persist the bootstrap configuration for recovery.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Persistent {
    pub term: Term,
    pub voted_for: Option<NodeId>,
    pub log: Log,
    /// The initial cluster configuration before any log entries.
    /// Used when recovering and no config entry exists in log.
    pub bootstrap_config: Configuration,
}

/// The shared core state for all Raft roles.
///
/// This struct holds everything that:
/// 1. Must be persisted (term, `voted_for`, log, `bootstrap_config`)
/// 2. Is shared across all roles (`commit_index`, config)
/// 3. Tracks logical time (ticks, rng)
///
/// Role-specific state (`leader_id`, votes, `next_index`, `match_index`)
/// lives in the role structs.
pub struct Core {
    // Identity and configuration
    pub config: Config,

    // Persistent state (§3.8)
    pub persistent: Persistent,

    // Volatile state - all servers. §3.8: the commit index may restart at
    // zero; `restore` starts it at the snapshot, which holds committed entries.
    pub commit_index: LogIndex,
    pub last_applied: LogIndex,

    // Logical time
    pub ticks: u64,
    rng: u64,
}

impl Core {
    /// Create a new Core with the given configuration.
    ///
    /// The `voters` slice is the initial cluster membership (bootstrap config).
    pub fn new(config: Config, voters: &[NodeId]) -> Self {
        let rng = config.id.0.wrapping_mul(0x0005_DEEC_E66D).wrapping_add(0xB);
        let bootstrap = Configuration::simple(voters.to_vec());
        let persistent = Persistent { bootstrap_config: bootstrap, ..Persistent::default() };
        Self { config, persistent, commit_index: 0, last_applied: 0, ticks: 0, rng }
    }

    /// Restore from persisted state. A snapshot holds only committed
    /// entries, and the caller restores the state machine from it.
    pub fn restore(config: Config, persistent: Persistent) -> Self {
        let rng = config.id.0.wrapping_mul(0x0005_DEEC_E66D).wrapping_add(0xB);
        let snapshot_index = persistent.log.snapshot_index();
        Self {
            config,
            persistent,
            commit_index: snapshot_index,
            last_applied: snapshot_index,
            ticks: 0,
            rng,
        }
    }

    /// What the log's snapshot covers.
    pub fn snapshot_meta(&self) -> SnapshotMeta {
        let index = self.log().snapshot_index();
        SnapshotMeta {
            index,
            term: self.log().snapshot_term(),
            configuration: self.config_at(index),
        }
    }

    #[inline]
    pub fn id(&self) -> NodeId {
        self.config.id
    }

    #[inline]
    pub fn term(&self) -> Term {
        self.persistent.term
    }

    #[inline]
    pub fn log(&self) -> &Log {
        &self.persistent.log
    }

    #[inline]
    pub fn log_mut(&mut self) -> &mut Log {
        &mut self.persistent.log
    }

    pub(crate) fn proposal_limit_exceeded(&self, commands: &[Command]) -> bool {
        let last_index = self.log().last_index();
        assert!(self.commit_index <= last_index, "commit index cannot exceed the log");
        let entries = self.log().slice(self.commit_index + 1, last_index);
        let Ok(uncommitted_entries) = u64::try_from(entries.len().saturating_add(commands.len()))
        else {
            return true;
        };
        if uncommitted_entries > self.config.max_uncommitted_entries {
            return true;
        }

        let proposed = commands.iter().map(|command| u64::try_from(command.0.len()).ok());
        entries
            .iter()
            .map(|entry| Some(entry.payload.command_len()))
            .chain(proposed)
            .try_fold(0_u64, |total, bytes| total.checked_add(bytes?))
            .is_none_or(|bytes| bytes > self.config.max_uncommitted_bytes)
    }

    /// Update term if the given term is higher. Returns true if term changed.
    ///
    /// Invariant: term is monotonically increasing.
    /// Figure 3.1, All Servers: a term T > currentTerm sets currentTerm = T,
    /// and the new term has no vote yet (§3.3).
    pub fn maybe_update_term(&mut self, term: Term) -> bool {
        if term > self.persistent.term {
            self.persistent.term = term;
            self.persistent.voted_for = None;
            true
        } else {
            false
        }
    }

    /// Increment term and vote for self. Used when becoming candidate.
    /// Figure 3.1, Candidates: increment currentTerm, vote for self (§3.4);
    /// §4.2.2: only a member of the latest configuration votes for itself.
    pub fn start_election(&mut self) {
        let can_vote_for_self = self.is_voter();
        self.persistent.term += 1;
        self.persistent.voted_for = can_vote_for_self.then_some(self.config.id);
    }

    /// Record a vote for a candidate.
    ///
    /// This is idempotent: voting for the same candidate twice is allowed.
    pub fn vote_for(&mut self, candidate: NodeId) {
        debug_assert!(
            self.persistent.voted_for.is_none() || self.persistent.voted_for == Some(candidate),
            "Attempted to vote for {candidate:?} but already voted for {:?}",
            self.persistent.voted_for
        );
        self.persistent.voted_for = Some(candidate);
    }

    /// Check if we can vote for a candidate (haven't voted or voted for them).
    /// Figure 3.1, `RequestVote` receiver step 2: "If votedFor is null or
    /// candidateId"; §3.4: at most one vote per term.
    pub fn can_vote_for(&self, candidate: NodeId) -> bool {
        self.persistent.voted_for.is_none() || self.persistent.voted_for == Some(candidate)
    }

    /// Check if candidate's log is at least as up-to-date as ours.
    ///
    /// "Raft determines which of two logs is more up-to-date by comparing
    /// the index and term of the last entries in the logs." (§3.6.1)
    pub fn log_is_up_to_date(&self, last_term: Term, last_index: LogIndex) -> bool {
        let our_term = self.persistent.log.last_term();
        let our_index = self.persistent.log.last_index();
        // §3.6.1: the later last term wins; with equal terms the longer log wins.
        (last_term, last_index) >= (our_term, our_index)
    }

    /// Generate a random election timeout in [min, max).
    /// §3.4: "election timeouts are chosen randomly from a fixed interval".
    pub fn random_election_timeout(&mut self) -> u64 {
        let (min, max) = self.config.election_timeout;
        min + self.rand() % (max - min)
    }

    fn rand(&mut self) -> u64 {
        // xorshift64
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    /// Get the effective configuration.
    ///
    /// This is the latest configuration from the log, or the bootstrap config
    /// if no config entries exist. Per §4.1, each server uses the latest
    /// configuration in its log, committed or not.
    pub fn effective_config(&self) -> Configuration {
        self.config_at(self.persistent.log.last_index())
    }

    /// Get the effective configuration at a specific log index.
    pub fn config_at(&self, index: LogIndex) -> Configuration {
        self.persistent
            .log
            .config_at(index)
            .cloned()
            .unwrap_or_else(|| self.persistent.bootstrap_config.clone())
    }

    /// Check if there's a pending (uncommitted) configuration change.
    /// §4.1: a new change waits until the previous one's entry commits.
    pub fn has_pending_config(&self) -> bool {
        self.persistent.log.pending_config_index(self.commit_index).is_some()
    }

    /// Get the index of the pending config change, if any.
    pub fn pending_config_index(&self) -> Option<LogIndex> {
        self.persistent.log.pending_config_index(self.commit_index)
    }

    /// Check if this node is in the effective configuration.
    pub fn is_voter(&self) -> bool {
        self.effective_config().is_voter(self.config.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_basics() {
        let config = Configuration::simple(vec![NodeId(0), NodeId(1), NodeId(2)]);
        assert_eq!(config.voter_count(), 3);
        let (q, _) = config.quorum_sizes();
        assert_eq!(q, 2);
        assert!(config.is_voter(NodeId(1)));
        assert!(!config.is_member(NodeId(99)));
    }

    #[test]
    fn config_peers() {
        let config = Configuration::simple(vec![NodeId(0), NodeId(1), NodeId(2)]);
        let peers: Vec<_> = config.voter_peers(NodeId(1)).collect();
        assert_eq!(peers, vec![NodeId(0), NodeId(2)]);
    }
}
