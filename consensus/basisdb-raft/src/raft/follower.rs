//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Follower role.
//!
//! A follower:
//! - Responds to `AppendEntries` from the leader
//! - Grants votes to candidates with up-to-date logs
//! - Starts an election if election timeout elapses
//!
//! Follower-specific state:
//! - `leader`: the current known leader (if any)
//! - `election_deadline`: when to start an election

use crate::{LogIndex, NodeId};

use super::StepResult;
use super::core::Core;
use super::event::{
    AppendRequest, AppendResponse, Effects, Event, InstallSnapshotRequest, InstallSnapshotResponse,
    Message, Payload, PreVoteRequest, PreVoteResponse, ReadIndexRequest, ReadIndexResponse,
    VoteRequest, VoteResponse,
};
use super::log::Entry;

/// Follower role state.
#[derive(Debug, Clone)]
pub struct Follower {
    /// Known leader for this term.
    pub leader: Option<NodeId>,
    /// Tick at which to start an election.
    pub election_deadline: u64,
    /// Tick when we last heard from a leader (for disruptive-vote guard).
    pub last_contact_tick: Option<u64>,
}

impl Follower {
    /// Create a new follower with a random election deadline (§3.4: timeouts
    /// drawn from a fixed interval keep split votes rare).
    pub fn new(core: &mut Core, leader: Option<NodeId>) -> Self {
        let timeout = core.random_election_timeout();
        Self { leader, election_deadline: core.ticks + timeout, last_contact_tick: None }
    }

    /// Create a follower from persisted state. It may have acknowledged a
    /// leader's lease before it stopped, and keeps no record of that, so it
    /// counts its restart as leader contact and refuses votes until a
    /// minimum election timeout passes (§6.4.1: a quorum's acknowledgment
    /// promises no other leader for about an election timeout).
    pub fn restored(core: &mut Core) -> Self {
        let mut follower = Self::new(core, None);
        follower.last_contact_tick = Some(core.ticks);
        follower
    }

    /// Create a follower after processing a leader-contacting RPC.
    pub fn after_leader_contact(core: &mut Core, leader: Option<NodeId>) -> Self {
        let mut follower = Self::new(core, leader);
        follower.last_contact_tick = Some(core.ticks);
        follower
    }

    /// Ticks until election timeout.
    pub fn ticks_until_deadline(&self, ticks: u64) -> u64 {
        self.election_deadline.saturating_sub(ticks)
    }

    /// Process an event. Returns transition (if any) and effects.
    pub fn step(&mut self, core: &mut Core, event: Event) -> StepResult {
        match event {
            Event::Tick => self.handle_tick(core),
            // DiskWriteComplete is only relevant for leader
            Event::DiskWriteComplete(_) => StepResult::none(),
            Event::Message(msg) => {
                // §4.2.3: within the minimum election timeout of hearing from a
                // leader, neither update the term nor grant a vote. A transfer
                // election has the leader's permission to disrupt it (§4.2.3),
                // as etcd's campaignTransfer does.
                if matches!(
                    msg.payload,
                    Payload::VoteRequest(VoteRequest { transfer: false, .. })
                        | Payload::PreVoteRequest(_)
                ) && self.recently_heard_from_leader(core)
                {
                    return StepResult::stay(Self::reject_due_to_active_leader(core, &msg));
                }

                // PreVoteRequest doesn't update term (handled separately)
                if let Payload::PreVoteRequest(req) = msg.payload {
                    return StepResult::stay(Self::handle_prevote_request(
                        core, msg.from, msg.term, req,
                    ));
                }

                // Figure 3.1, All Servers: a term T > currentTerm sets currentTerm = T.
                let mut term_updated = false;
                if msg.term > core.term() {
                    term_updated = core.maybe_update_term(msg.term);
                    self.reset_deadline(core);
                    if matches!(
                        msg.payload,
                        Payload::AppendRequest(_)
                            | Payload::ReadIndexRequest(_)
                            | Payload::Heartbeat { .. }
                    ) {
                        self.leader = Some(msg.from);
                    }
                }

                // Figure 3.1, receivers step 1: reply false if term < currentTerm (§3.3).
                if msg.term < core.term() {
                    return StepResult::stay(Self::reject_stale(core, &msg));
                }

                let StepResult { transition, mut effects } = match msg.payload {
                    Payload::VoteRequest(req) => self.handle_vote_request(core, msg.from, req),
                    Payload::AppendRequest(req) => self.handle_append_request(core, msg.from, &req),
                    Payload::Heartbeat { commit } => self.handle_heartbeat(core, msg.from, commit),
                    Payload::ReadIndexRequest(req) => {
                        self.handle_read_index_request(core, msg.from, req)
                    }
                    Payload::InstallSnapshotRequest(req) => {
                        self.handle_install_snapshot(core, msg.from, req)
                    }
                    // §3.10: TimeoutNow has the effect of the election timer firing.
                    Payload::TimeoutNow if self.leader == Some(msg.from) => {
                        StepResult::to_transfer_candidate(Effects::none())
                    }
                    _ => StepResult::none(),
                };

                // Figure 3.1, State: currentTerm is on stable storage before replying (§3.8).
                if term_updated {
                    effects = effects.with_persist();
                }
                StepResult { transition, effects }
            }
        }
    }

    fn handle_tick(&mut self, core: &mut Core) -> StepResult {
        core.ticks += 1;
        // Figure 3.1, Followers: an election timeout with no AppendEntries from
        // the leader and no vote granted converts to candidate (§3.4).
        if core.ticks >= self.election_deadline {
            // §9.6: Pre-Vote asks a majority before the term is incremented.
            if core.config.prevote {
                StepResult::to_precandidate(Effects::none())
            } else {
                StepResult::to_candidate(Effects::none())
            }
        } else {
            StepResult::none()
        }
    }

    fn handle_vote_request(
        &mut self,
        core: &mut Core,
        from: NodeId,
        req: VoteRequest,
    ) -> StepResult {
        // §3.6.1: deny the vote if this log is more up-to-date than the candidate's.
        let dominated = core.log_is_up_to_date(req.last_log_term, req.last_log_index);
        // Granted without consulting this server's configuration (§4.1): the
        // candidate counts only voters of its own toward its quorum.
        // Figure 3.1, RequestVote receiver step 2: votedFor is null or candidateId (§3.4).
        let granted = core.can_vote_for(from) && dominated;

        let mut effects = Effects::none();
        if granted {
            core.vote_for(from);
            // Figure 3.1, Followers: granting a vote restarts the election timeout.
            self.reset_deadline(core);
            // §3.8: votedFor is persisted before the reply, so a restart cannot vote twice.
            effects = effects.with_persist();
        }

        let resp = Message {
            from: core.id(),
            to: from,
            term: core.term(),
            payload: Payload::VoteResponse(VoteResponse { granted }),
        };
        StepResult::stay(effects.with_message(resp))
    }

    fn handle_append_request(
        &mut self,
        core: &mut Core,
        from: NodeId,
        req: &AppendRequest,
    ) -> StepResult {
        // §6.2: followers track the leader's identity to redirect clients.
        self.leader = Some(from);
        self.record_contact(core);
        // §3.4: valid RPCs from the leader keep this server a follower.
        self.reset_deadline(core);

        // A committed prefix matches every leader's log (Leader Completeness, §3.6.3), so an
        // append below it, whose entries this log may have compacted, is answered with the
        // commit index, as etcd's handleAppendEntries does.
        if req.prev_log_index < core.commit_index {
            let resp = Message {
                from: core.id(),
                to: from,
                term: core.term(),
                payload: Payload::AppendResponse(AppendResponse {
                    success: true,
                    last_log_index: core.commit_index,
                }),
            };
            return StepResult::stay(Effects::none().with_message(resp));
        }

        // Figure 3.1, AppendEntries receiver step 2: reply false if the log has no
        // entry at prevLogIndex whose term matches prevLogTerm (§3.5 consistency check).
        if req.prev_log_index > 0
            && (req.prev_log_index > core.log().last_index()
                || core.log().term_at(req.prev_log_index) != req.prev_log_term)
        {
            // Hint below the rejected index, or a leader whose log is no longer
            // than this divergent one would retry the same index forever.
            // §4.2.1: the follower's log length lets the leader cap nextIndex.
            let hint = core.log().last_index().min(req.prev_log_index - 1);
            let resp = Message {
                from: core.id(),
                to: from,
                term: core.term(),
                payload: Payload::AppendResponse(AppendResponse {
                    success: false,
                    last_log_index: hint,
                }),
            };
            return StepResult::stay(Effects::none().with_message(resp));
        }

        let mut persist = false;
        for entry in &req.entries {
            let existing_term = core.log().term_at(entry.index);
            // Figure 3.1, AppendEntries receiver step 3: delete a conflicting
            // entry and all that follow it (§3.5).
            if existing_term != 0 && existing_term != entry.term {
                core.log_mut().truncate_after(entry.index - 1);
            }
            // Figure 3.1, AppendEntries receiver step 4: append entries not
            // already in the log, so a repeated RPC is harmless (§3.7).
            if entry.index > core.log().last_index() {
                core.log_mut().append(Entry {
                    term: entry.term,
                    index: entry.index,
                    payload: entry.payload.clone(),
                });
                persist = true;
                // §4.1: a configuration entry takes effect once it is in the log.
            }
        }

        // Figure 3.1, AppendEntries receiver step 5: commitIndex =
        // min(leaderCommit, index of last new entry).
        let last_new = req.entries.last().map_or(req.prev_log_index, |entry| entry.index);
        core.commit_index = core.commit_index.max(req.leader_commit.min(last_new));

        // §3.8: new entries are persisted before the reply counts them toward commitment.
        let mut effects = Effects::none();
        if persist {
            effects = effects.with_persist();
        }

        let resp = Message {
            from: core.id(),
            to: from,
            term: core.term(),
            payload: Payload::AppendResponse(AppendResponse {
                success: true,
                last_log_index: last_new,
            }),
        };
        StepResult::stay(effects.with_message(resp))
    }

    /// Record the leader's contact. A heartbeat carries no entries, so it
    /// commits only what this log already holds and never changes the log.
    fn handle_heartbeat(&mut self, core: &mut Core, from: NodeId, commit: LogIndex) -> StepResult {
        self.leader = Some(from);
        self.record_contact(core);
        self.reset_deadline(core);
        core.commit_index = core.commit_index.max(commit.min(core.log().last_index()));

        let resp = Message {
            from: core.id(),
            to: from,
            term: core.term(),
            payload: Payload::HeartbeatResponse,
        };
        StepResult::stay(Effects::none().with_message(resp))
    }

    /// Handle read-index heartbeat request (§6.4 step 3: acknowledge the
    /// leader's new round of heartbeats).
    fn handle_read_index_request(
        &mut self,
        core: &mut Core,
        from: NodeId,
        req: ReadIndexRequest,
    ) -> StepResult {
        self.leader = Some(from);
        self.record_contact(core);
        self.reset_deadline(core);

        let resp = Message {
            from: core.id(),
            to: from,
            term: core.term(),
            payload: Payload::ReadIndexResponse(ReadIndexResponse {
                id: req.id,
                read_index: req.read_index,
            }),
        };
        StepResult::stay(Effects::none().with_message(resp))
    }

    /// Handle `InstallSnapshot` RPC (Figure 5.3).
    ///
    /// Figure 5.3, receiver implementation:
    /// 1. Reply immediately if term < currentTerm (in `step`).
    /// 2. to 4. Create the file, write each chunk at its offset, and wait for
    ///    `done` (the node's transport receives the whole file first).
    /// 5. If lastIndex is larger than the latest snapshot's, save the file and
    ///    the Raft state (lastIndex, lastTerm, lastConfig).
    /// 6. If an entry has lastIndex's index and term, discard the log through
    ///    lastIndex, retain the entries after it, and reply.
    /// 7. Otherwise discard the entire log.
    /// 8. Reset the state machine from the snapshot and load lastConfig (the
    ///    node, on the `install_snapshot` effect).
    fn handle_install_snapshot(
        &mut self,
        core: &mut Core,
        from: NodeId,
        req: InstallSnapshotRequest,
    ) -> StepResult {
        self.leader = Some(from);
        self.record_contact(core);
        self.reset_deadline(core);

        let meta = req.meta;
        let (id, term, last_included_index) = (core.id(), core.term(), meta.index);
        let reply = move |success| {
            Effects::none().with_message(Message {
                from: id,
                to: from,
                term,
                payload: Payload::InstallSnapshotResponse(InstallSnapshotResponse {
                    success,
                    last_included_index,
                }),
            })
        };

        // Already covered: answer again so a retransmit cannot wedge the leader.
        // Figure 5.3 step 5 saves only a snapshot past the latest one.
        if meta.index <= core.log().snapshot_index() {
            return StepResult::stay(reply(true));
        }
        // A committed prefix is never replaced, and an installed snapshot
        // behind the applied index would roll the state machine back.
        if meta.index <= core.commit_index {
            let matches = core.log().term_at(meta.index) == meta.term;
            return StepResult::stay(reply(matches));
        }

        // Figure 5.3 steps 5 to 7: save the metadata, keep a matching suffix,
        // else discard the entire log.
        core.log_mut().install_snapshot(meta.index, meta.term, meta.configuration.clone());
        core.commit_index = meta.index;
        core.last_applied = core.last_applied.max(meta.index);

        StepResult::stay(reply(true).with_persist().with_install_snapshot(meta))
    }

    fn reject_stale(core: &Core, msg: &Message) -> Effects {
        let payload = match &msg.payload {
            Payload::VoteRequest(_) => Payload::VoteResponse(VoteResponse { granted: false }),
            Payload::AppendRequest(_) => Payload::AppendResponse(AppendResponse {
                success: false,
                last_log_index: core.log().last_index(),
            }),
            Payload::ReadIndexRequest(req) => Payload::ReadIndexResponse(ReadIndexResponse {
                id: req.id,
                read_index: req.read_index,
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

    fn reject_due_to_active_leader(core: &Core, msg: &Message) -> Effects {
        // §4.2.3: deny the vote without updating the term, so the leader stays.
        let payload = match &msg.payload {
            Payload::PreVoteRequest(_) => {
                Payload::PreVoteResponse(PreVoteResponse { term: core.term(), granted: false })
            }
            Payload::VoteRequest(_) => Payload::VoteResponse(VoteResponse { granted: false }),
            _ => return Effects::none(),
        };
        Effects::none().with_message(Message {
            from: core.id(),
            to: msg.from,
            term: core.term(),
            payload,
        })
    }

    fn handle_prevote_request(
        core: &Core,
        from: NodeId,
        msg_term: u64,
        req: PreVoteRequest,
    ) -> Effects {
        // §9.6: grant a pre-vote if the candidate's log is up-to-date enough and
        // no leader was heard from for a baseline election timeout (in `step`).
        // Grant pre-vote if:
        // 1. Candidate's next_term is greater than our term
        // 2. Candidate's log is at least as up-to-date as ours
        let dominated = core.log_is_up_to_date(req.last_log_term, req.last_log_index);
        let term_ok = req.next_term > core.term();
        let granted = term_ok && dominated;

        Effects::none().with_message(Message {
            from: core.id(),
            to: from,
            term: msg_term,
            payload: Payload::PreVoteResponse(PreVoteResponse { term: core.term(), granted }),
        })
    }

    fn recently_heard_from_leader(&self, core: &Core) -> bool {
        let Some(last_contact_tick) = self.last_contact_tick else {
            return false;
        };
        let min_timeout = core.config.election_timeout.0;
        core.ticks.saturating_sub(last_contact_tick) < min_timeout
    }

    fn reset_deadline(&mut self, core: &mut Core) {
        let timeout = core.random_election_timeout();
        self.election_deadline = core.ticks + timeout;
    }

    fn record_contact(&mut self, core: &Core) {
        self.last_contact_tick = Some(core.ticks);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Command;

    use super::super::Transition;
    use super::super::core::Config;
    use super::super::event::SnapshotMeta;
    use super::super::log::EntryPayload;
    use super::super::membership::Configuration;

    fn test_setup() -> (Core, Follower) {
        let config = Config::new(NodeId(0))
            .with_election_timeout(10, 20) // Use smaller values for tests
            .with_prevote(false); // Disable PreVote for existing tests
        let mut core = Core::new(config, &[NodeId(0), NodeId(1), NodeId(2)]);
        let follower = Follower::new(&mut core, None);
        (core, follower)
    }

    #[test]
    fn grants_vote_to_candidate_outside_config() {
        let config = Config::new(NodeId(0)).with_prevote(false);
        let mut core = Core::new(config, &[NodeId(0), NodeId(1)]);
        core.persistent.term = 1;
        let mut follower = Follower::new(&mut core, None);

        let msg = Message {
            from: NodeId(2),
            to: NodeId(0),
            term: 2,
            payload: Payload::VoteRequest(VoteRequest {
                last_log_index: 0,
                last_log_term: 0,
                transfer: false,
            }),
        };

        let StepResult { effects, .. } = follower.step(&mut core, Event::Message(msg));
        assert_eq!(core.persistent.voted_for, Some(NodeId(2)));
        if let Payload::VoteResponse(resp) = &effects.messages[0].payload {
            assert!(resp.granted);
        } else {
            panic!("expected VoteResponse");
        }
    }

    #[test]
    fn timeout_now_triggers_election() {
        let (mut core, mut follower) = test_setup();
        core.persistent.term = 1;
        follower.leader = Some(NodeId(1));

        let msg = Message { from: NodeId(1), to: NodeId(0), term: 1, payload: Payload::TimeoutNow };

        let StepResult { transition, .. } = follower.step(&mut core, Event::Message(msg));
        assert!(matches!(transition, Transition::ToTransferCandidate));
    }

    // --- Snapshot tests ---

    #[test]
    fn accepts_install_snapshot() {
        let (mut core, mut follower) = test_setup();
        core.persistent.term = 1;

        // Add some entries
        for i in 1..=3 {
            core.log_mut().append(Entry {
                term: 1,
                index: i,
                payload: EntryPayload::Command(Command(vec![i as u8])),
            });
        }

        let msg = Message {
            from: NodeId(1),
            to: NodeId(0),
            term: 1,
            payload: Payload::InstallSnapshotRequest(InstallSnapshotRequest {
                meta: SnapshotMeta {
                    index: 5,
                    term: 1,
                    configuration: Configuration::simple(vec![NodeId(0), NodeId(1), NodeId(2)]),
                },
            }),
        };

        let StepResult { transition, effects } = follower.step(&mut core, Event::Message(msg));
        assert!(matches!(transition, Transition::Stay));
        assert!(effects.persist);

        // Log should be cleared and snapshot installed
        assert_eq!(core.log().snapshot_index(), 5);
        assert_eq!(core.log().snapshot_term(), 1);
        assert!(core.log().is_empty());

        // Leader should be set
        assert_eq!(follower.leader, Some(NodeId(1)));

        // Response should be success
        if let Payload::InstallSnapshotResponse(resp) = &effects.messages[0].payload {
            assert!(resp.success);
            assert_eq!(resp.last_included_index, 5);
        } else {
            panic!("expected InstallSnapshotResponse");
        }
    }

    #[test]
    fn install_snapshot_resets_deadline() {
        let (mut core, mut follower) = test_setup();
        core.persistent.term = 1;

        // Advance time
        for _ in 0..5 {
            follower.step(&mut core, Event::Tick);
        }
        let deadline_before = follower.election_deadline;

        let msg = Message {
            from: NodeId(1),
            to: NodeId(0),
            term: 1,
            payload: Payload::InstallSnapshotRequest(InstallSnapshotRequest {
                meta: SnapshotMeta {
                    index: 3,
                    term: 1,
                    configuration: Configuration::simple(vec![NodeId(0), NodeId(1), NodeId(2)]),
                },
            }),
        };
        follower.step(&mut core, Event::Message(msg));

        assert!(follower.election_deadline > deadline_before);
    }

    #[test]
    fn rejects_stale_snapshot() {
        let (mut core, mut follower) = test_setup();
        core.persistent.term = 2;

        // We already have a snapshot at index 5
        core.log_mut().install_snapshot(5, 1, Configuration::simple(vec![NodeId(0)]));

        let msg = Message {
            from: NodeId(1),
            to: NodeId(0),
            term: 2,
            payload: Payload::InstallSnapshotRequest(InstallSnapshotRequest {
                meta: SnapshotMeta {
                    index: 3,
                    term: 1,
                    configuration: Configuration::simple(vec![NodeId(0), NodeId(1), NodeId(2)]),
                },
            }),
        };

        let StepResult { effects, .. } = follower.step(&mut core, Event::Message(msg));

        // Should not change snapshot
        assert_eq!(core.log().snapshot_index(), 5);

        // Already covered by our snapshot: acknowledged so the leader moves on
        if let Payload::InstallSnapshotResponse(resp) = &effects.messages[0].payload {
            assert!(resp.success);
            assert_eq!(resp.last_included_index, 3);
        } else {
            panic!("expected InstallSnapshotResponse");
        }
    }

    #[test]
    fn rejects_snapshot_that_would_discard_committed_suffix() {
        let (mut core, mut follower) = test_setup();
        core.persistent.term = 2;
        for i in 1..=5 {
            core.log_mut().append(Entry {
                term: 1,
                index: i,
                payload: EntryPayload::Command(Command(vec![i as u8])),
            });
        }
        core.commit_index = 5;

        let msg = Message {
            from: NodeId(1),
            to: NodeId(0),
            term: 2,
            payload: Payload::InstallSnapshotRequest(InstallSnapshotRequest {
                meta: SnapshotMeta {
                    index: 3,
                    term: 2,
                    configuration: Configuration::simple(vec![NodeId(0), NodeId(1), NodeId(2)]),
                },
            }),
        };

        let StepResult { effects, .. } = follower.step(&mut core, Event::Message(msg));

        assert_eq!(core.log().last_index(), 5);
        if let Payload::InstallSnapshotResponse(resp) = &effects.messages[0].payload {
            assert!(!resp.success);
            assert_eq!(resp.last_included_index, 3);
        } else {
            panic!("expected InstallSnapshotResponse");
        }
    }
}
