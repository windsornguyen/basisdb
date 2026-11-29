//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Linearizable reads: read-index rounds (§6.4) and leases (§6.4.1).

use std::collections::BTreeSet;

use crate::{LogIndex, NodeId, ReadIndex, ReadIndexError};

use super::super::StepResult;
use super::super::core::{Core, ReadOnly};
use super::super::event::{Effects, Message, Payload, ReadIndexRequest, ReadIndexResponse};
use super::super::membership::Configuration;
use super::Leader;

/// A lease lasts the minimum election timeout divided by this factor, the
/// clock drift between servers the lease assumes at most (§6.4.1, Figure 6.3:
/// start + election timeout / clock drift bound).
const LEASE_DRIFT_FACTOR: u64 = 2;

#[derive(Debug, Clone)]
pub(super) struct PendingReadIndex {
    id: u64,
    read_index: LogIndex,
    configuration: Configuration,
    acks: BTreeSet<NodeId>,
    /// Tick the round started, from which a quorum's lease runs.
    sent_at: u64,
}

impl Leader {
    /// Check whether a read is confirmed and applied. Only a round that
    /// started after the read began confirms it: an earlier round's quorum
    /// says nothing about entries a later leader committed since.
    pub fn read_index_ready(&self, core: &Core, read: ReadIndex) -> bool {
        // §6.4 step 3 (a quorum confirmed a round) and step 4 (the state
        // machine has applied through readIndex).
        read.term == core.term()
            && self.confirmed_round >= read.round
            && core.last_applied >= read.index
    }

    /// Start a read-index quorum round (§6.4), or confirm the read at once
    /// while a lease holds (§6.4.1).
    pub fn request_read_index(
        &mut self,
        core: &Core,
    ) -> Result<(ReadIndex, Effects), ReadIndexError> {
        // §6.4 step 1: the leader has committed an entry from its current term.
        let committed_in_term = Self::current_term_commit_index(core).is_some();
        // §6.4 step 2: readIndex is the current commit index.
        let (index, term) = (core.commit_index, core.term());
        // §6.4.1: while the lease holds, reply without a round of messages; a
        // leader "would need to expire its lease before transferring leadership".
        if core.config.read_only == ReadOnly::LeaseBased
            && !self.lease_fenced
            && core.ticks < self.lease_expiry
            && committed_in_term
        {
            let read = ReadIndex { index, term, round: self.confirmed_round };
            return Ok((read, Effects::none()));
        }

        if let Some(pending) = &self.pending_read_index {
            return Err(ReadIndexError::ReadInProgress { read_index: pending.read_index });
        }
        // §6.4 step 1 waits for the no-op; this refuses, and the node waits and retries.
        if !committed_in_term {
            return Err(ReadIndexError::CurrentTermNotCommitted);
        }
        // §6.4 step 3: a new round of heartbeats, acknowledged by a majority.
        let (round, effects) = self.start_read_index(core);
        Ok((ReadIndex { index, term, round }, effects))
    }

    /// Resend a pending round on each heartbeat, or under leases start one,
    /// so a quorum keeps renewing the lease.
    pub(super) fn heartbeat_reads(&mut self, core: &Core) -> Effects {
        if let Some(pending) = &self.pending_read_index {
            return Self::read_index_requests(core, pending);
        }
        if core.config.read_only == ReadOnly::LeaseBased
            && Self::current_term_commit_index(core).is_some()
        {
            return self.start_read_index(core).1;
        }
        Effects::none()
    }

    /// Start a round and return its id, which confirms reads that began
    /// before it.
    fn start_read_index(&mut self, core: &Core) -> (u64, Effects) {
        let id = self.next_read_id;
        self.next_read_id += 1;
        let pending = PendingReadIndex {
            id,
            read_index: core.commit_index,
            configuration: core.effective_config(),
            acks: BTreeSet::from([core.id()]),
            sent_at: core.ticks,
        };

        if pending.configuration.has_quorum(|voter| pending.acks.contains(&voter)) {
            self.confirm(core, &pending);
            return (id, Effects::none());
        }
        let effects = Self::read_index_requests(core, &pending);
        self.pending_read_index = Some(pending);
        (id, effects)
    }

    /// A quorum acknowledged leadership after the round started, so no
    /// other leader can have committed before it (§6.4 step 3), nor elected
    /// before the lease ends (§6.4.1).
    fn confirm(&mut self, core: &Core, pending: &PendingReadIndex) {
        self.confirmed_round = self.confirmed_round.max(pending.id);
        self.lease_expiry = pending.sent_at + core.config.election_timeout.0 / LEASE_DRIFT_FACTOR;
    }

    fn read_index_requests(core: &Core, pending: &PendingReadIndex) -> Effects {
        Effects::none().with_messages(pending.configuration.voter_peers(core.id()).map(|to| {
            Message {
                from: core.id(),
                to,
                term: core.term(),
                payload: Payload::ReadIndexRequest(ReadIndexRequest {
                    id: pending.id,
                    read_index: pending.read_index,
                }),
            }
        }))
    }

    pub(super) fn handle_read_index_response(
        &mut self,
        core: &Core,
        from: NodeId,
        resp: ReadIndexResponse,
    ) -> StepResult {
        let Some(pending) = &mut self.pending_read_index else {
            return StepResult::none();
        };
        if !pending.configuration.is_voter(from) {
            return StepResult::none();
        }
        if pending.id != resp.id || pending.read_index != resp.read_index {
            return StepResult::none();
        }

        pending.acks.insert(from);
        // §6.4 step 3: acknowledgments from a majority of the cluster confirm leadership.
        if pending.configuration.has_quorum(|voter| pending.acks.contains(&voter))
            && let Some(pending) = self.pending_read_index.take()
        {
            self.confirm(core, &pending);
        }
        StepResult::none()
    }
}
