//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Candidate role.
//!
//! A candidate:
//! - Increments term and votes for self on entry
//! - Sends `RequestVote` to all peers
//! - Wins election with majority votes → becomes Leader
//! - Times out → restarts election (stays Candidate)
//! - Discovers higher term → becomes Follower
//! - Receives `AppendEntries` from leader → becomes Follower
//!
//! Candidate-specific state:
//! - `votes`: set of peers who voted for us
//! - `election_deadline`: when to restart election

use crate::NodeId;

use super::StepResult;
use super::core::Core;
use super::event::{
    AppendResponse, Effects, Event, Message, Payload, PreVoteRequest, PreVoteResponse, VoteRequest,
    VoteResponse,
};

/// Candidate role state.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// Set of peers who granted their vote (including self).
    pub votes: std::collections::BTreeSet<NodeId>,
    /// Tick at which to restart election.
    pub election_deadline: u64,
    /// Tick when we last heard from a leader (for disruptive-vote guard).
    pub last_contact_tick: u64,
}

impl Candidate {
    /// Create a new candidate, starting an election.
    ///
    /// This increments the term, votes for self, and sends `RequestVote` to all
    /// peers. A `transfer` election runs on the leader's `TimeoutNow`.
    pub fn new(core: &mut Core, transfer: bool) -> (Self, Effects) {
        // Figure 3.1, Candidates: increment currentTerm and vote for self (§3.4).
        core.start_election();

        // §3.4: each candidate restarts its randomized election timeout.
        let timeout = core.random_election_timeout();
        let mut candidate = Self {
            votes: std::collections::BTreeSet::new(),
            election_deadline: core.ticks + timeout,
            last_contact_tick: core.ticks.saturating_sub(core.config.election_timeout.0),
        };

        // A server outside its latest configuration may campaign, but it
        // does not own a vote in that configuration (§4.2.2).
        if core.is_voter() {
            candidate.votes.insert(core.id());
        }

        let config = core.effective_config();

        // Single-node cluster: immediate win
        if config.voter_count() == 1 && config.is_voter(core.id()) {
            return (candidate, Effects::none().with_persist());
        }

        // Figure 3.1, Candidates: send RequestVote to the other voters, carrying
        // the last log entry's index and term for §3.6.1.
        let req = VoteRequest {
            last_log_index: core.log().last_index(),
            last_log_term: core.log().last_term(),
            transfer,
        };

        let peers: Vec<_> = config.voter_peers(core.id()).collect();
        let messages: Vec<_> = peers
            .into_iter()
            .map(|peer| Message {
                from: core.id(),
                to: peer,
                term: core.term(),
                payload: Payload::VoteRequest(req),
            })
            .collect();

        (candidate, Effects::none().with_persist().with_messages(messages))
    }

    /// Ticks until election timeout.
    pub fn ticks_until_deadline(&self, ticks: u64) -> u64 {
        self.election_deadline.saturating_sub(ticks)
    }

    /// Check if we have enough votes to win.
    ///
    /// Figure 3.1, Candidates: votes from a majority of servers win (§3.4).
    /// For joint consensus, requires majorities from both old and new configs (§4.3).
    pub fn has_quorum(&self, core: &Core) -> bool {
        let config = core.effective_config();
        config.has_quorum(|voter| self.votes.contains(&voter))
    }

    /// Process an event. Returns transition (if any) and effects.
    pub fn step(&mut self, core: &mut Core, event: Event) -> StepResult {
        match event {
            Event::Tick => self.handle_tick(core),
            // DiskWriteComplete is only relevant for leader
            Event::DiskWriteComplete(_) => StepResult::none(),
            Event::Message(msg) => {
                if matches!(
                    msg.payload,
                    Payload::VoteRequest(VoteRequest { transfer: false, .. })
                        | Payload::PreVoteRequest(_)
                ) && self.recently_heard_from_leader(core)
                {
                    // §4.2.3: deny the vote without updating the term after recent leader contact.
                    return StepResult::stay(Self::deny_vote(core, &msg));
                }

                // PreVoteRequest doesn't update term (handled separately)
                if let Payload::PreVoteRequest(req) = msg.payload {
                    return StepResult::stay(Self::handle_prevote_request(
                        core, msg.from, msg.term, req,
                    ));
                }

                // Figure 3.1, All Servers: a term T > currentTerm sets currentTerm = T
                // and converts to follower (§3.3).
                if msg.term > core.term() {
                    core.maybe_update_term(msg.term);
                    let leader = matches!(
                        msg.payload,
                        Payload::AppendRequest(_) | Payload::Heartbeat { .. }
                    )
                    .then_some(msg.from);
                    return StepResult::to_follower(leader, Effects::none().with_persist());
                }

                // §3.4: a smaller term is rejected and the candidate continues.
                if msg.term < core.term() {
                    return StepResult::stay(Self::reject_stale(core, &msg));
                }

                match msg.payload {
                    Payload::VoteResponse(resp) => self.handle_vote_response(core, msg.from, resp),
                    // Figure 3.1, Candidates: AppendEntries from the new leader of
                    // this term converts to follower (§3.4).
                    Payload::AppendRequest(_)
                    | Payload::InstallSnapshotRequest(_)
                    | Payload::Heartbeat { .. } => self.handle_leader_contact(core, msg.from),
                    // Figure 3.1, RequestVote receiver step 2: this term's vote went to self.
                    Payload::VoteRequest(_) => Self::handle_vote_request(core, msg.from),
                    _ => StepResult::none(),
                }
            }
        }
    }

    fn handle_tick(&mut self, core: &mut Core) -> StepResult {
        core.ticks += 1;
        if self.recently_heard_from_leader(core) {
            // Stay candidate but defer election restart while leader is active
            self.election_deadline = core.ticks + core.random_election_timeout();
            return StepResult::none();
        }
        // Figure 3.1, Candidates: if the election timeout elapses, start a new
        // election; §3.4: a split vote resolves on the next randomized timeout.
        if core.ticks >= self.election_deadline {
            StepResult::to_candidate(Effects::none())
        } else {
            StepResult::none()
        }
    }

    fn handle_vote_response(
        &mut self,
        core: &mut Core,
        from: NodeId,
        resp: VoteResponse,
    ) -> StepResult {
        if !resp.granted {
            return StepResult::none();
        }

        // A set: a duplicated grant counts once toward the majority.
        self.votes.insert(from);

        // Figure 3.1, Candidates: votes from a majority of servers make this server leader (§3.4).
        if self.has_quorum(core) {
            StepResult::to_leader(Effects::none())
        } else {
            StepResult::none()
        }
    }

    fn handle_leader_contact(&mut self, core: &Core, from: NodeId) -> StepResult {
        // Another leader exists for this term: step down
        // (This shouldn't happen if election safety holds, but handle gracefully)
        self.last_contact_tick = core.ticks;
        StepResult::to_follower_after_contact(Some(from), Effects::none())
    }

    fn handle_vote_request(core: &Core, from: NodeId) -> StepResult {
        // We already voted for ourselves this term
        let resp = Message {
            from: core.id(),
            to: from,
            term: core.term(),
            payload: Payload::VoteResponse(VoteResponse { granted: false }),
        };
        StepResult::stay(Effects::none().with_message(resp))
    }

    fn recently_heard_from_leader(&self, core: &Core) -> bool {
        let min_timeout = core.config.election_timeout.0;
        core.ticks.saturating_sub(self.last_contact_tick) < min_timeout
    }

    fn deny_vote(core: &Core, msg: &Message) -> Effects {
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
        // As a candidate, we've already voted for ourselves and incremented term.
        // Grant pre-vote only if their next_term is higher than ours and log is up-to-date.
        // §9.6: the same log comparison as a vote (§3.6.1), without a term change.
        let dominated = core.log_is_up_to_date(req.last_log_term, req.last_log_index);
        let candidate_is_voter = core.effective_config().is_voter(from);
        let term_ok = req.next_term > core.term();
        let granted = candidate_is_voter && term_ok && dominated;

        Effects::none().with_message(Message {
            from: core.id(),
            to: from,
            term: msg_term,
            payload: Payload::PreVoteResponse(PreVoteResponse { term: core.term(), granted }),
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
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::core::Config;

    #[test]
    fn non_voter_candidate_does_not_vote_for_self() {
        let config = Config::new(NodeId(0));
        let mut core = Core::new(config, &[NodeId(1), NodeId(2)]);
        let (candidate, effects) = Candidate::new(&mut core, false);

        assert_eq!(core.persistent.voted_for, None);
        assert!(!candidate.votes.contains(&NodeId(0)));
        assert!(!candidate.has_quorum(&core));
        assert_eq!(effects.messages.len(), 2);
    }
}
