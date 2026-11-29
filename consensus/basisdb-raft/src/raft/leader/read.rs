//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Linearizable reads: read-index rounds (§6.4) and leases (§6.4.1).

use std::collections::BTreeSet;

use crate::{LogIndex, NodeId, ReadIndexError};

use super::super::StepResult;
use super::super::core::{Core, ReadOnly};
use super::super::event::{Effects, Message, Payload, ReadIndexRequest, ReadIndexResponse};
use super::super::membership::Configuration;
use super::Leader;

/// A lease lasts the minimum election timeout divided by this factor, the
/// clock drift between servers the lease assumes at most (§6.4.1).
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
    /// Check if this leader can serve a read at its current commit index (§6.4).
    pub fn can_serve_reads(&self, core: &Core) -> bool {
        Self::current_term_commit_index(core).is_some()
            && self.confirmed_read_index >= core.commit_index
            && core.last_applied >= core.commit_index
    }

    /// Get the highest read index confirmed by a quorum.
    #[inline]
    pub fn read_index(&self, _core: &Core) -> LogIndex {
        self.confirmed_read_index
    }

    /// Check whether a requested read index is confirmed and applied.
    pub fn read_index_ready(&self, core: &Core, read_index: LogIndex) -> bool {
        self.confirmed_read_index >= read_index && core.last_applied >= read_index
    }

    /// Start a read-index quorum round (§6.4), or confirm the read at once
    /// while a lease holds (§6.4.1).
    pub fn request_read_index(
        &mut self,
        core: &Core,
    ) -> Result<(LogIndex, Effects), ReadIndexError> {
        let committed_in_term = Self::current_term_commit_index(core).is_some();
        if core.config.read_only == ReadOnly::LeaseBased
            && !self.lease_fenced
            && core.ticks < self.lease_expiry
            && committed_in_term
        {
            self.confirmed_read_index = self.confirmed_read_index.max(core.commit_index);
            return Ok((core.commit_index, Effects::none()));
        }

        if let Some(pending) = &self.pending_read_index {
            return Err(ReadIndexError::ReadInProgress { read_index: pending.read_index });
        }
        if !committed_in_term {
            return Err(ReadIndexError::CurrentTermNotCommitted);
        }
        Ok((core.commit_index, self.start_read_index(core)))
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
            return self.start_read_index(core);
        }
        Effects::none()
    }

    fn start_read_index(&mut self, core: &Core) -> Effects {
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
            return Effects::none();
        }
        let effects = Self::read_index_requests(core, &pending);
        self.pending_read_index = Some(pending);
        effects
    }

    /// A quorum acknowledged leadership after the round started, so no
    /// other leader can have committed before it, nor elected before the
    /// lease ends.
    fn confirm(&mut self, core: &Core, pending: &PendingReadIndex) {
        self.confirmed_read_index = self.confirmed_read_index.max(pending.read_index);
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
        if pending.configuration.has_quorum(|voter| pending.acks.contains(&voter))
            && let Some(pending) = self.pending_read_index.take()
        {
            self.confirm(core, &pending);
        }
        StepResult::none()
    }
}
