//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Leader role.
//!
//! A leader:
//! - Sends heartbeats (empty `AppendEntries`) periodically
//! - Replicates log entries to all followers
//! - Tracks replication progress per peer (`progress`)
//! - Commits entries once replicated to a majority
//! - Steps down on discovering higher term
//!
//! Leader-specific state:
//! - `progress`: match index, next index and flow state of each peer
//! - `heartbeat_deadline`: when to send next heartbeat

mod read;
mod replication;
mod transfer;

use std::collections::{BTreeMap, BTreeSet};

use crate::{Command, LogIndex, NodeId};

use super::StepResult;
use super::core::Core;
use super::event::{
    AppendResponse, Effects, Event, Message, Payload, PreVoteResponse, VoteRequest, VoteResponse,
};
use super::log::{Entry, EntryPayload};
use super::membership::{ConfigChange, ConfigChangeError};
use super::progress::Progress;
use read::PendingReadIndex;
use replication::Heartbeat;
use transfer::Transfer;

/// Result of processing committed config entries.
enum ConfigCommitResult {
    /// Continue processing (appended `C_new`, may need to commit it).
    Continue(Effects),
    /// Must step down (removed from config), with optional leadership transfer.
    StepDown(Effects),
    /// No config changes, done.
    Done,
}

/// Leader role state.
#[derive(Debug, Clone)]
pub struct Leader {
    /// Replication progress of each member, this leader's own disk included.
    pub(crate) progress: BTreeMap<NodeId, Progress>,
    /// Tick at which to send next heartbeat.
    pub heartbeat_deadline: u64,
    /// Monotonic id for read-index quorum rounds.
    next_read_id: u64,
    /// Read-index quorum round waiting for follower confirmations.
    pending_read_index: Option<PendingReadIndex>,
    /// Highest read-index round a quorum has answered.
    confirmed_round: u64,
    /// Tick before which this leader may serve reads without a round (§6.4.1).
    lease_expiry: u64,
    /// Set once this term sends `TimeoutNow`: the target's election skips
    /// the voters' recent-leader guard, and a delayed copy can start it
    /// after the transfer aborts, so no lease holds for the rest of the term.
    lease_fenced: bool,
    /// Peers heard from in the current check-quorum window (§6.2).
    active: BTreeSet<NodeId>,
    /// Tick at which the current check-quorum window closes.
    quorum_deadline: u64,
    /// Leadership transfer waiting for its target to catch up and win.
    transfer: Option<Transfer>,
}

impl Leader {
    /// Create a new leader, sending initial heartbeats.
    pub fn new(core: &mut Core) -> (Self, Effects) {
        // Commit an entry in this term at once (§6.4 step 1; Figure 6.1, Rules
        // for Leaders: "Upon becoming leader, append no-op entry to log"):
        // reads and membership changes wait on it, and an idle cluster would
        // otherwise never provide one.
        let prev_last = core.log().last_index();
        let last_index = prev_last + 1;
        let term = core.term();
        core.log_mut().append(Entry { term, index: last_index, payload: EntryPayload::Noop });
        // Figure 3.1, leader state: nextIndex starts at the leader's last log index
        // + 1 (the no-op's), matchIndex at 0 (§3.5).
        let progress =
            core.effective_config().all_nodes().map(|id| (id, Progress::new(last_index))).collect();

        let mut leader = Self {
            progress,
            heartbeat_deadline: core.ticks + core.config.heartbeat_interval,
            next_read_id: 1,
            pending_read_index: None,
            confirmed_round: 0,
            lease_expiry: 0,
            lease_fenced: false,
            active: BTreeSet::new(),
            quorum_deadline: core.ticks + core.config.election_timeout.0,
            transfer: None,
        };

        leader.record_own_append(core);
        let (commit_effects, _) = leader.maybe_commit(core);
        // Figure 3.1, Leaders: upon election, send AppendEntries to each server (§3.4).
        let effects =
            leader.broadcast_append(core, Heartbeat::Send).with_persist().merge(commit_effects);

        (leader, effects)
    }

    /// Without parallel disk write the caller persists before sending, so
    /// the leader's own log counts toward a quorum as soon as it is appended
    /// (§10.2.1: the leader's match index marks what its disk holds).
    fn record_own_append(&mut self, core: &Core) {
        if core.config.parallel_disk_write {
            return;
        }
        let last_index = core.log().last_index();
        let own = self.progress.entry(core.id()).or_insert_with(|| Progress::new(last_index + 1));
        own.match_index = last_index;
    }

    fn match_index(&self, id: NodeId) -> LogIndex {
        self.progress.get(&id).map_or(0, |progress| progress.match_index)
    }

    /// Ticks until heartbeat.
    pub fn ticks_until_deadline(&self, ticks: u64) -> u64 {
        self.heartbeat_deadline.saturating_sub(ticks)
    }

    pub(crate) fn current_term_commit_index(core: &Core) -> Option<LogIndex> {
        let term = core.term();
        for idx in (1..=core.commit_index).rev() {
            if core.log().term_at(idx) == term {
                return Some(idx);
            }
            // Optimization: stop if we hit an older term (entries are in term order)
            if core.log().term_at(idx) < term {
                break;
            }
        }
        None
    }

    /// Propose a batch of commands for replication (§10.2.2 batching).
    /// Figure 3.1, Leaders: a client command is appended to the local log (§3.5).
    ///
    /// Returns (index of the first command, effects, `should_step_down`). The
    /// caller should check `should_step_down` and transition to follower if true.
    pub fn propose(
        &mut self,
        core: &mut Core,
        commands: Vec<Command>,
    ) -> (LogIndex, Effects, bool) {
        let first = core.log().last_index() + 1;
        let term = core.term();
        for (index, command) in (first..).zip(commands) {
            core.log_mut().append(Entry { term, index, payload: EntryPayload::Command(command) });
        }
        self.record_own_append(core);

        // Try to commit (important for single-node clusters)
        let (commit_effects, should_step_down) = self.maybe_commit(core);

        let effects =
            self.broadcast_append(core, Heartbeat::Skip).with_persist().merge(commit_effects);

        (first, effects, should_step_down)
    }

    /// Propose a configuration change.
    ///
    /// Per §4.1, the new configuration takes effect immediately when appended
    /// (not when committed). Only one config change can be pending at a time.
    /// Figure 4.1 gives the `AddServer` and `RemoveServer` receiver steps.
    ///
    /// Returns (index, effects, `should_step_down`) on success.
    pub fn propose_config_change(
        &mut self,
        core: &mut Core,
        change: &ConfigChange,
    ) -> Result<(LogIndex, Effects, bool), ConfigChangeError> {
        if self.transferring() {
            return Err(ConfigChangeError::TransferInProgress);
        }

        // Validate the change
        let current = core.effective_config();
        change.validate(&current)?;

        // §4.2.1: a new server joins as a non-voting member and is promoted only
        // once caught up. Stricter than Figure 4.1 AddServer step 2's rounds: the
        // learner must hold the whole log, and the caller retries otherwise.
        if let ConfigChange::AddVoter(id) = *change {
            // If we're promoting a learner, ensure it is caught up.
            if current.is_learner(id) {
                let progressed = self.match_index(id);
                let need = core.log().last_index();
                if progressed < need {
                    return Err(ConfigChangeError::LearnerNotCaughtUp {
                        id,
                        have: progressed,
                        need,
                    });
                }
            } else {
                // Should have been rejected by validate(), but double-check.
                return Err(ConfigChangeError::PromoteRequiresLearner(id));
            }
        }

        // Figure 4.1, AddServer step 3 and RemoveServer step 2: the previous
        // configuration must be committed (§4.1); refused here, not waited on.
        if core.has_pending_config() {
            return Err(ConfigChangeError::ChangeInProgress);
        }

        // Ongaro's 2015 correction to single-server changes (raft-dev, "bug in
        // single-server membership changes"): until this leader commits an
        // entry in its term, an uncommitted configuration from an earlier
        // leader may still win, and two configurations could have disjoint
        // quorums.
        if Self::current_term_commit_index(core).is_none() {
            return Err(ConfigChangeError::CurrentTermNotCommitted);
        }

        // Apply the change to get new configuration
        let new_config = change.apply(&current);

        // Create config entry
        let index = core.log().last_index() + 1;
        let entry = Entry { term: core.term(), index, payload: EntryPayload::Config(new_config) };
        core.log_mut().append(entry);

        // §4.1: the configuration takes effect once appended, and the entry is
        // replicated to the new configuration's servers.
        self.reinit_progress(core);

        // Try to commit (important for single-node clusters)
        let (commit_effects, should_step_down) = self.maybe_commit(core);

        // Replicate to followers (including any new ones)
        let effects =
            self.broadcast_append(core, Heartbeat::Skip).with_persist().merge(commit_effects);

        Ok((index, effects, should_step_down))
    }

    /// Start replication progress for any new members.
    fn reinit_progress(&mut self, core: &Core) {
        let last_index = core.log().last_index();
        for id in core.effective_config().all_nodes() {
            self.progress.entry(id).or_insert_with(|| Progress::new(last_index + 1));
        }
        self.record_own_append(core);
    }

    /// Process an event. Returns transition (if any) and effects.
    pub fn step(&mut self, core: &mut Core, event: Event) -> StepResult {
        match event {
            Event::Tick => self.handle_tick(core),
            Event::DiskWriteComplete(index) => self.handle_disk_write_complete(core, index),
            Event::Message(msg) => {
                // PreVoteRequest doesn't update term - deny as leader
                if let Payload::PreVoteRequest(_) = msg.payload {
                    return StepResult::stay(Self::deny_prevote(core, msg.from));
                }

                // Figure 3.1, All Servers: a term T > currentTerm sets currentTerm = T
                // and converts to follower (§3.3). Unlike §4.2.4, a leader does not
                // ignore a higher-term RequestVote; only followers and candidates
                // apply the §4.2.3 guard.
                if msg.term > core.term() {
                    // Check-quorum proves a quorum heard from this leader within an
                    // election timeout, so such a vote request is disruptive (§4.2.3).
                    if core.config.check_quorum
                        && matches!(
                            msg.payload,
                            Payload::VoteRequest(VoteRequest { transfer: false, .. })
                        )
                    {
                        return StepResult::none();
                    }
                    core.maybe_update_term(msg.term);
                    let leader = matches!(
                        msg.payload,
                        Payload::AppendRequest(_) | Payload::Heartbeat { .. }
                    )
                    .then_some(msg.from);
                    return StepResult::to_follower(leader, Effects::none().with_persist());
                }

                // Figure 3.1, receivers step 1: reply false if term < currentTerm (§3.3).
                if msg.term < core.term() {
                    return StepResult::stay(Self::reject_stale(core, &msg));
                }

                // §6.2: any message of this term counts toward check-quorum.
                self.active.insert(msg.from);
                match msg.payload {
                    Payload::AppendResponse(resp) => {
                        self.handle_append_response(core, msg.from, resp)
                    }
                    Payload::InstallSnapshotResponse(resp) => {
                        self.handle_install_snapshot_response(core, msg.from, resp)
                    }
                    Payload::ReadIndexResponse(resp) => {
                        self.handle_read_index_response(core, msg.from, resp)
                    }
                    Payload::VoteRequest(_) => Self::handle_vote_request(core, msg.from),
                    Payload::HeartbeatResponse => self.handle_heartbeat_response(core, msg.from),
                    _ => StepResult::none(),
                }
            }
        }
    }

    /// Handle disk write completion (§10.2.1 parallel disk write).
    ///
    /// Called by the IO layer when persistent state has been written to disk.
    /// Updates the leader's own `match_index`, which may allow more commits.
    fn handle_disk_write_complete(&mut self, core: &mut Core, index: LogIndex) -> StepResult {
        let own = self.progress.entry(core.id()).or_insert_with(|| Progress::new(index + 1));
        if index > own.match_index {
            own.match_index = index;

            // Check if we can now commit more entries
            let (effects, should_step_down) = self.maybe_commit(core);
            if should_step_down {
                return StepResult::to_follower(None, effects);
            }
            return StepResult::stay(effects);
        }
        StepResult::none()
    }

    fn handle_tick(&mut self, core: &mut Core) -> StepResult {
        core.ticks += 1;
        self.expire_transfer(core);
        // §6.2, Figure 6.1 Rules for Leaders: step down if an election timeout
        // elapses without a successful round of heartbeats to a majority.
        if core.config.check_quorum && core.ticks >= self.quorum_deadline {
            self.active.insert(core.id());
            let active = std::mem::take(&mut self.active);
            if !core.effective_config().has_quorum(|voter| active.contains(&voter)) {
                return StepResult::to_follower(None, Effects::none());
            }
            self.quorum_deadline = core.ticks + core.config.election_timeout.0;
        }
        // Figure 3.1, Leaders: repeat heartbeats during idle periods to prevent
        // election timeouts (§3.4).
        if core.ticks >= self.heartbeat_deadline {
            self.heartbeat_deadline = core.ticks + core.config.heartbeat_interval;
            for progress in self.progress.values_mut() {
                progress.heartbeat();
            }
            let effects = self.broadcast_append(core, Heartbeat::Send);
            StepResult::stay(effects.merge(self.heartbeat_reads(core)))
        } else {
            StepResult::none()
        }
    }

    fn handle_vote_request(core: &Core, from: NodeId) -> StepResult {
        // Figure 3.1, RequestVote receiver step 2: this term's vote went to self.
        let resp = Message {
            from: core.id(),
            to: from,
            term: core.term(),
            payload: Payload::VoteResponse(VoteResponse { granted: false }),
        };
        StepResult::stay(Effects::none().with_message(resp))
    }

    fn deny_prevote(core: &Core, from: NodeId) -> Effects {
        // §9.6: a server hearing from a valid leader denies pre-votes, and a
        // leader hears from itself.
        Effects::none().with_message(Message {
            from: core.id(),
            to: from,
            term: core.term(),
            payload: Payload::PreVoteResponse(PreVoteResponse {
                term: core.term(),
                granted: false,
            }),
        })
    }

    fn reject_stale(core: &Core, msg: &Message) -> Effects {
        let payload = match &msg.payload {
            Payload::VoteRequest(_) => Payload::VoteResponse(VoteResponse { granted: false }),
            Payload::AppendRequest(_) => Payload::AppendResponse(AppendResponse {
                success: false,
                last_log_index: core.log().last_index(),
            }),
            Payload::Heartbeat { .. } => Payload::HeartbeatResponse,
            _ => return Effects::none(),
        };
        Effects::none().with_message(Message {
            from: core.id(),
            to: msg.from,
            term: core.term(),
            payload,
        })
    }

    /// Try to advance `commit_index` based on `match_index` majority.
    ///
    /// For joint consensus, requires majorities from both old and new configs.
    /// Returns (effects, `should_step_down`) where:
    /// - effects: messages to send (e.g., for auto-completing joint consensus or leadership transfer)
    /// - `should_step_down`: true if we should step down (removed from config)
    pub fn maybe_commit(&mut self, core: &mut Core) -> (Effects, bool) {
        let mut effects = Effects::none();

        // Loop handles the case where committing C_{old,new} triggers C_new append,
        // which may itself commit immediately in single-node clusters.
        loop {
            let old_commit = core.commit_index;

            // Advance commit index to highest replicated entry from current term
            self.advance_commit_index(core);

            if core.commit_index == old_commit {
                break; // No progress
            }

            // Process any newly committed config entries
            match self.process_committed_configs(core, old_commit) {
                ConfigCommitResult::Continue(e) => {
                    effects = effects.merge(e);
                    // Continue loop to try committing any newly appended C_new
                }
                ConfigCommitResult::StepDown(e) => return (effects.merge(e), true),
                ConfigCommitResult::Done => break,
            }
        }

        (effects, false)
    }

    /// Find the highest log index that has quorum and update `commit_index`.
    ///
    /// Only commits entries from the current term (§3.6.2).
    /// Figure 3.1, Leaders: "If there exists an N such that N > commitIndex, a
    /// majority of matchIndex[i] ≥ N, and log[N].term == currentTerm: set
    /// commitIndex = N (§3.5, §3.6)."
    fn advance_commit_index(&self, core: &mut Core) {
        // §4.1: the latest configuration decides commitment; a joint one
        // needs both majorities (§4.3).
        let config = core.effective_config();
        let max_possible = core.log().last_index();

        // Search from highest to lowest, stopping at first quorum
        for candidate in (core.commit_index + 1..=max_possible).rev() {
            // §3.6.2: commit only entries from the current term by counting
            // replicas; earlier entries commit with them (Log Matching).
            if core.log().term_at(candidate) != core.term() {
                continue; // Only commit entries from current term
            }

            // §10.2.1: the leader's own match index counts only what its disk holds.
            let has_quorum = config.has_quorum(|voter| self.match_index(voter) >= candidate);

            if has_quorum {
                core.commit_index = candidate;
                return;
            }
        }
    }

    /// Process config entries that were just committed.
    ///
    /// Returns whether to continue (possibly appended `C_new`), step down, or done.
    fn process_committed_configs(
        &mut self,
        core: &mut Core,
        old_commit: LogIndex,
    ) -> ConfigCommitResult {
        for idx in (old_commit + 1)..=core.commit_index {
            let Some(entry) = core.log().get(idx) else { continue };
            let EntryPayload::Config(ref cfg) = entry.payload else { continue };

            // §4.2.2, Figure 4.1 RemoveServer step 4: a removed leader steps
            // down once C_new commits, not before.
            if !cfg.is_voter(core.id()) {
                // Try to transfer leadership before stepping down (§4.2.2, §3.10)
                let transfer_effects = self.try_auto_transfer(core, cfg);
                return ConfigCommitResult::StepDown(transfer_effects);
            }

            // Auto-complete joint consensus (§4.3):
            // once C_{old,new} commits, "it is now safe for the leader to create
            // a log entry describing C_new"
            if let Some(target) = cfg.transition_target() {
                let effects = self.append_transition_target(core, target);
                return ConfigCommitResult::Continue(effects);
            }
        }
        ConfigCommitResult::Done
    }

    /// Append the `C_new` config to complete a joint consensus transition.
    fn append_transition_target(
        &mut self,
        core: &mut Core,
        target: super::membership::Configuration,
    ) -> Effects {
        let term = core.term();
        let new_index = core.log().last_index() + 1;
        core.log_mut().append(Entry {
            term,
            index: new_index,
            payload: EntryPayload::Config(target),
        });

        self.reinit_progress(core);
        self.broadcast_append(core, Heartbeat::Skip).with_persist()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::Transition;
    use super::super::core::Config;
    use super::super::event::{InstallSnapshotResponse, ReadIndexRequest, ReadIndexResponse};
    use super::super::log::EntryPayload;
    use super::super::membership::Configuration;
    use crate::ReadIndexError;

    fn test_setup() -> (Core, Leader, Effects) {
        let config = Config::new(NodeId(0))
            .with_heartbeat_interval(5) // Use smaller values for tests
            // Disable optimizations for backward-compatible tests
            .with_parallel_disk_write(false)
            .with_pipelining(false);
        let mut core = Core::new(config, &[NodeId(0), NodeId(1), NodeId(2)]);
        core.persistent.term = 1;
        let (leader, effects) = Leader::new(&mut core);
        (core, leader, effects)
    }

    // --- Snapshot tests ---

    #[test]
    fn detects_slow_follower_needing_snapshot() {
        let (mut core, mut leader, _) = test_setup();

        // Add entries after the no-op at index 1 and take a snapshot
        for i in 2..=5 {
            core.log_mut().append(Entry {
                term: 1,
                index: i,
                payload: EntryPayload::Command(Command(vec![i as u8])),
            });
        }
        core.log_mut().truncate_prefix(3, 1); // Snapshot covers 1-3

        // Follower is behind (next_index = 1, but entry 1 is gone)
        leader.progress.get_mut(&NodeId(1)).unwrap().next_index = 1;
        // The heartbeat unpauses the probe Leader::new sent.
        leader.progress.get_mut(&NodeId(1)).unwrap().heartbeat();

        // Attempt to send append - should detect snapshot needed
        let effects = leader.send_append_to(&core, NodeId(1), Heartbeat::Send);

        // Should emit SendSnapshot effect instead of AppendRequest
        assert_eq!(effects.send_snapshots.len(), 1);
        let snap = &effects.send_snapshots[0];
        assert_eq!(snap.to, NodeId(1));
        assert_eq!(snap.meta.index, 3);
        assert_eq!(snap.meta.term, 1);
        assert_eq!(
            snap.meta.configuration,
            Configuration::simple(vec![NodeId(0), NodeId(1), NodeId(2)])
        );

        // Should NOT emit AppendRequest message
        assert!(effects.messages.is_empty());
    }

    #[test]
    fn install_snapshot_response_advances_follower_progress() {
        let (mut core, mut leader, _) = test_setup();
        leader.progress.get_mut(&NodeId(1)).unwrap().next_index = 1;
        leader.progress.get_mut(&NodeId(1)).unwrap().match_index = 0;

        let msg = Message {
            from: NodeId(1),
            to: NodeId(0),
            term: 1,
            payload: Payload::InstallSnapshotResponse(InstallSnapshotResponse {
                success: true,
                last_included_index: 3,
            }),
        };

        let StepResult { transition, .. } = leader.step(&mut core, Event::Message(msg));

        assert!(matches!(transition, Transition::Stay));
        assert_eq!(leader.progress[&NodeId(1)].match_index, 3);
        assert_eq!(leader.progress[&NodeId(1)].next_index, 4);
    }

    #[test]
    fn stale_install_snapshot_response_does_not_regress_progress() {
        let (mut core, mut leader, _) = test_setup();
        leader.progress.get_mut(&NodeId(1)).unwrap().next_index = 11;
        leader.progress.get_mut(&NodeId(1)).unwrap().match_index = 10;

        let msg = Message {
            from: NodeId(1),
            to: NodeId(0),
            term: 1,
            payload: Payload::InstallSnapshotResponse(InstallSnapshotResponse {
                success: true,
                last_included_index: 3,
            }),
        };

        leader.step(&mut core, Event::Message(msg));

        assert_eq!(leader.progress[&NodeId(1)].match_index, 10);
        assert_eq!(leader.progress[&NodeId(1)].next_index, 11);
    }

    // --- Read index tests (§6.4) ---

    #[test]
    fn cannot_serve_reads_without_current_term_commit() {
        let config = Config::new(NodeId(0))
            .with_heartbeat_interval(5)
            .with_parallel_disk_write(false)
            .with_pipelining(false);
        let mut core = Core::new(config, &[NodeId(0), NodeId(1), NodeId(2)]);

        // Entry from previous term, ahead of the new leader's no-op
        core.log_mut().append(Entry {
            term: 0, // Old term
            index: 1,
            payload: EntryPayload::Command(Command(vec![])),
        });
        core.persistent.term = 1;
        let (mut leader, _) = Leader::new(&mut core);

        // No entries committed yet
        assert!(matches!(
            leader.request_read_index(&core),
            Err(ReadIndexError::CurrentTermNotCommitted)
        ));

        // "Commit" the previous-term entry
        core.commit_index = 1;

        // Still can't serve reads - no current term entry committed
        assert!(matches!(
            leader.request_read_index(&core),
            Err(ReadIndexError::CurrentTermNotCommitted)
        ));
    }

    #[test]
    fn single_voter_confirms_read_at_once() {
        // Use single-node cluster where propose commits immediately
        let config = Config::new(NodeId(0)).with_parallel_disk_write(false).with_pipelining(false);
        let mut single_core = Core::new(config, &[NodeId(0)]);
        single_core.persistent.term = 1;
        let (mut single_leader, _) = Leader::new(&mut single_core);

        // Propose commits immediately in single-node cluster
        single_leader.propose(&mut single_core, vec![Command(vec![42])]);
        single_core.last_applied = 2;

        let (read, effects) = single_leader.request_read_index(&single_core).unwrap();
        assert_eq!(read.index, 2);
        assert!(effects.messages.is_empty());
        assert!(single_leader.read_index_ready(&single_core, read));
    }

    /// A round confirmed before a read began does not confirm the read: a
    /// newer leader may have committed since, so only the read's own round,
    /// or a later one, proves this leader still led after the read began.
    #[test]
    fn earlier_round_does_not_confirm_a_later_read() {
        let (mut core, mut leader, _) = test_setup();
        core.log_mut().append(Entry {
            term: 1,
            index: 2,
            payload: EntryPayload::Command(Command(vec![1])),
        });
        core.commit_index = 2;
        core.last_applied = 2;
        let ack = |id| {
            Event::Message(Message {
                from: NodeId(1),
                to: NodeId(0),
                term: 1,
                payload: Payload::ReadIndexResponse(ReadIndexResponse { id, read_index: 2 }),
            })
        };

        let (first, _) = leader.request_read_index(&core).unwrap();
        leader.step(&mut core, ack(first.round));
        assert!(leader.read_index_ready(&core, first));

        let (second, _) = leader.request_read_index(&core).unwrap();
        assert_eq!(second.index, first.index);
        assert!(!leader.read_index_ready(&core, second));
        leader.step(&mut core, ack(second.round));
        assert!(leader.read_index_ready(&core, second));
    }

    #[test]
    fn read_index_waits_for_heartbeat_quorum() {
        let (mut core, mut leader, _) = test_setup();
        core.log_mut().append(Entry {
            term: 1,
            index: 2,
            payload: EntryPayload::Command(Command(vec![1])),
        });
        core.commit_index = 2;
        core.last_applied = 2;

        let (read, effects) = leader.request_read_index(&core).unwrap();

        assert_eq!(read.index, 2);
        assert_eq!(effects.messages.len(), 2);
        assert!(matches!(
            effects.messages[0].payload,
            Payload::ReadIndexRequest(ReadIndexRequest { id: 1, read_index: 2 })
        ));
        assert!(!leader.read_index_ready(&core, read));

        let msg = Message {
            from: NodeId(1),
            to: NodeId(0),
            term: 1,
            payload: Payload::ReadIndexResponse(ReadIndexResponse {
                id: 1,
                read_index: read.index,
            }),
        };
        leader.step(&mut core, Event::Message(msg));

        assert!(leader.read_index_ready(&core, read));
    }

    #[test]
    fn stale_read_index_response_is_ignored() {
        let (mut core, mut leader, _) = test_setup();
        core.log_mut().append(Entry {
            term: 1,
            index: 2,
            payload: EntryPayload::Command(Command(vec![1])),
        });
        core.commit_index = 2;
        core.last_applied = 2;

        let (read, _) = leader.request_read_index(&core).unwrap();
        let stale = Message {
            from: NodeId(1),
            to: NodeId(0),
            term: 1,
            payload: Payload::ReadIndexResponse(ReadIndexResponse {
                id: 99,
                read_index: read.index,
            }),
        };
        leader.step(&mut core, Event::Message(stale));

        assert!(!leader.read_index_ready(&core, read));
    }

    #[test]
    fn pending_read_index_retries_on_heartbeat() {
        let (mut core, mut leader, _) = test_setup();
        core.log_mut().append(Entry {
            term: 1,
            index: 2,
            payload: EntryPayload::Command(Command(vec![1])),
        });
        core.commit_index = 2;
        core.last_applied = 2;

        let (read, _) = leader.request_read_index(&core).unwrap();
        leader.heartbeat_deadline = core.ticks;

        let StepResult { effects, .. } = leader.step(&mut core, Event::Tick);
        let retries = effects
            .messages
            .iter()
            .filter(|msg| matches!(msg.payload, Payload::ReadIndexRequest(_)))
            .count();

        assert_eq!(retries, 2);
        leader.step(
            &mut core,
            Event::Message(Message {
                from: NodeId(1),
                to: NodeId(0),
                term: 1,
                payload: Payload::ReadIndexResponse(ReadIndexResponse {
                    id: 1,
                    read_index: read.index,
                }),
            }),
        );
        assert!(leader.read_index_ready(&core, read));
    }

    #[test]
    fn read_index_uses_request_configuration_for_quorum() {
        let (mut core, mut leader, _) = test_setup();
        core.log_mut().append(Entry {
            term: 1,
            index: 2,
            payload: EntryPayload::Command(Command(vec![1])),
        });
        core.commit_index = 2;
        core.last_applied = 2;

        let (read, _) = leader.request_read_index(&core).unwrap();
        core.log_mut().append(Entry {
            term: 1,
            index: 3,
            payload: EntryPayload::Config(Configuration::simple([
                NodeId(0),
                NodeId(1),
                NodeId(2),
                NodeId(3),
            ])),
        });

        assert!(core.effective_config().is_voter(NodeId(3)));
        leader.step(
            &mut core,
            Event::Message(Message {
                from: NodeId(1),
                to: NodeId(0),
                term: 1,
                payload: Payload::ReadIndexResponse(ReadIndexResponse {
                    id: 1,
                    read_index: read.index,
                }),
            }),
        );

        assert!(leader.read_index_ready(&core, read));
    }

    #[test]
    fn read_index_returns_confirmed_index() {
        let config = Config::new(NodeId(0)).with_parallel_disk_write(false).with_pipelining(false);
        let mut core = Core::new(config, &[NodeId(0)]);
        core.persistent.term = 1;
        let (mut leader, _) = Leader::new(&mut core);

        // Propose multiple entries
        leader.propose(&mut core, vec![Command(vec![1])]);
        leader.propose(&mut core, vec![Command(vec![2])]);
        leader.propose(&mut core, vec![Command(vec![3])]);
        core.last_applied = 4;

        assert_eq!(core.commit_index, 4);
        let (read, _) = leader.request_read_index(&core).unwrap();
        assert_eq!(read.index, 4);
        assert!(leader.read_index_ready(&core, read));
    }
}
