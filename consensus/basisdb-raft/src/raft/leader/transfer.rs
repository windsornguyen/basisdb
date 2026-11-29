//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Leadership transfer (§3.10, §4.2.2).

use crate::{LogIndex, NodeId, TransferError};

use super::super::core::Core;
use super::super::event::{Effects, Message, Payload};
use super::super::membership::Configuration;
use super::Leader;
use super::replication::Heartbeat;

/// A transfer the leader started, pending until its deadline.
#[derive(Debug, Clone)]
pub(super) struct Transfer {
    target: NodeId,
    deadline: u64,
    timeout_now_sent: bool,
}

impl Leader {
    /// Transfer leadership to `target` (§3.10): stop taking proposals, catch
    /// the target up, then send it `TimeoutNow`.
    ///
    /// # Errors
    ///
    /// Returns an error if the target is this leader or not a voter, or if
    /// another transfer is pending.
    pub fn transfer_leadership(
        &mut self,
        core: &Core,
        target: NodeId,
    ) -> Result<Effects, TransferError> {
        if target == core.id() {
            return Err(TransferError::TargetIsSelf);
        }
        if !core.effective_config().is_voter(target) {
            return Err(TransferError::TargetNotVoter);
        }
        if self.transfer.is_some() {
            return Err(TransferError::TransferInProgress);
        }

        // §3.10: abort if the transfer does not complete within about an election timeout.
        let deadline = core.ticks + core.config.election_timeout.1;
        self.transfer = Some(Transfer { target, deadline, timeout_now_sent: false });
        let timeout_now = self.timeout_now_if_caught_up(core);
        // §3.10 step 2: bring the target's log up to date by normal replication.
        if timeout_now.messages.is_empty() {
            return Ok(self.send_append_to(core, target, Heartbeat::Send));
        }
        Ok(timeout_now)
    }

    /// Whether a transfer is pending, during which the leader takes no
    /// proposals, as §3.10 step 1 requires.
    pub(crate) fn transferring(&self) -> bool {
        self.transfer.is_some()
    }

    /// Send `TimeoutNow` once the pending transfer's target holds the
    /// leader's whole log (§3.10 step 3).
    pub(super) fn timeout_now_if_caught_up(&mut self, core: &Core) -> Effects {
        let Some(transfer) = &self.transfer else { return Effects::none() };
        let target = transfer.target;
        if transfer.timeout_now_sent || self.match_index(target) < core.log().last_index() {
            return Effects::none();
        }
        self.transfer = Some(Transfer { timeout_now_sent: true, ..transfer.clone() });
        Effects::none().with_message(self.timeout_now(core, target))
    }

    /// Abort a transfer whose target has not won within an election timeout.
    pub(super) fn expire_transfer(&mut self, core: &Core) {
        if self.transfer.as_ref().is_some_and(|transfer| core.ticks >= transfer.deadline) {
            self.transfer = None;
        }
    }

    fn timeout_now(&mut self, core: &Core, target: NodeId) -> Message {
        // §6.4.1: a leader must expire its lease before transferring leadership.
        self.lease_fenced = true;
        Message { from: core.id(), to: target, term: core.term(), payload: Payload::TimeoutNow }
    }

    /// Try to automatically transfer leadership to a caught-up voter (§4.2.2).
    ///
    /// Called when the leader is removed from the configuration. Finds the most
    /// caught-up voter in the new config and sends `TimeoutNow` to trigger immediate
    /// election.
    pub(super) fn try_auto_transfer(&mut self, core: &Core, new_config: &Configuration) -> Effects {
        let last_index = core.log().last_index();

        // Find voters in the new config that are caught up (match_index == last_index)
        // Prefer the one with highest match_index
        let mut best_target: Option<(NodeId, LogIndex)> = None;

        for voter in new_config.voters() {
            if voter == core.id() {
                continue; // Skip self
            }
            let match_idx = self.match_index(voter);
            if match_idx >= last_index {
                // Fully caught up - best possible target
                best_target = Some((voter, match_idx));
                break;
            }
            // Track best so far even if not fully caught up
            match best_target {
                None => best_target = Some((voter, match_idx)),
                Some((_, best_idx)) if match_idx > best_idx => {
                    best_target = Some((voter, match_idx));
                }
                _ => {}
            }
        }

        // Only send TimeoutNow if we found a caught-up target
        if let Some((target, match_idx)) = best_target
            && match_idx >= last_index
        {
            return Effects::none().with_message(self.timeout_now(core, target));
        }

        // No suitable target found - just step down and let election happen
        Effects::none()
    }
}
