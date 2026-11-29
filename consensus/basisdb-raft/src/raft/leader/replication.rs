//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Replication: appends and snapshots the leader sends each follower, and
//! the answers that move the follower's progress (§10.2.1, §10.2.2).

use crate::NodeId;

use super::super::StepResult;
use super::super::core::Core;
use super::super::event::{
    AppendRequest, AppendResponse, Effects, InstallSnapshotResponse, Message, Payload,
    SendSnapshot, SnapshotOutcome,
};
use super::super::log::Entry;
use super::super::progress::ProgressState;
use super::Leader;

/// Whether to send an append that carries no entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Heartbeat {
    /// Send one, or a `Heartbeat` in its place behind appends still in flight.
    Send,
    Skip,
    /// Send one even behind appends in flight, where it follows them and so probes for a lost one.
    Append,
}

impl Leader {
    /// Send `AppendEntries` to all peers.
    /// §3.5: issued in parallel to every other server; §4.2.1: learners too.
    pub(super) fn broadcast_append(&mut self, core: &Core, heartbeat: Heartbeat) -> Effects {
        core.effective_config().replication_peers(core.id()).fold(Effects::none(), |eff, peer| {
            eff.merge(self.send_append_to(core, peer, heartbeat))
        })
    }

    /// Send the next append the follower's progress allows, or a snapshot
    /// when the entries it needs are compacted (Chapter 5: "Raft detects this
    /// when the next entry needed in `AppendEntries` has already been discarded
    /// in the leader's log"). A follower receiving a snapshot gets a heartbeat
    /// in place of an empty append.
    pub(super) fn send_append_to(
        &mut self,
        core: &Core,
        to: NodeId,
        heartbeat: Heartbeat,
    ) -> Effects {
        let Some(progress) = self.progress.get_mut(&to) else { return Effects::none() };
        let snapshot_index = core.log().snapshot_index();
        // A follower in snapshot state gets a heartbeat while the transfer
        // runs, where Figure 5.3's chunks would reset its election timer.
        let window_open = match &progress.state {
            ProgressState::Snapshot { .. } if heartbeat == Heartbeat::Send => {
                return Effects::none().with_message(Message {
                    from: core.id(),
                    to,
                    term: core.term(),
                    payload: Payload::Heartbeat {
                        commit: core.commit_index.min(progress.match_index),
                    },
                });
            }
            ProgressState::Snapshot { .. } => return Effects::none(),
            ProgressState::Probe { paused } => !paused,
            ProgressState::Replicate { inflight } => inflight.len() < core.config.max_inflight_msgs,
        };

        if progress.next_index <= snapshot_index {
            // A paused probe after a failed transfer waits for the heartbeat before resending. A
            // full window does not wait, since an answer to its lost appends may never come.
            if progress.state == (ProgressState::Probe { paused: true }) {
                return Effects::none();
            }
            progress.state = ProgressState::Snapshot { index: snapshot_index };
            return Effects::none()
                .with_send_snapshot(SendSnapshot { to, meta: core.snapshot_meta() });
        }

        // Figure 3.1, Leaders: if last log index ≥ nextIndex, send entries
        // starting at nextIndex; prevLogIndex and prevLogTerm name the entry
        // before them (§3.5).
        let prev_log_index = progress.next_index - 1;
        let entries = if window_open { Self::batch(core, progress.next_index) } else { Vec::new() };
        if entries.is_empty() && heartbeat == Heartbeat::Skip {
            return Effects::none();
        }
        // An empty append that overtook one in flight would be refused, and a heartbeat never is.
        if entries.is_empty()
            && heartbeat == Heartbeat::Send
            && matches!(&progress.state, ProgressState::Replicate { inflight } if !inflight.is_empty())
        {
            return Effects::none().with_message(Message {
                from: core.id(),
                to,
                term: core.term(),
                payload: Payload::Heartbeat { commit: core.commit_index.min(progress.match_index) },
            });
        }
        match &mut progress.state {
            ProgressState::Probe { paused } => *paused = true,
            // §10.2.2: pipelining advances nextIndex optimistically, before the ack.
            ProgressState::Replicate { inflight } => {
                if let Some(last) = entries.last() {
                    inflight.push_back(last.index);
                    progress.next_index = last.index + 1;
                }
            }
            ProgressState::Snapshot { .. } => {}
        }

        Effects::none().with_message(Message {
            from: core.id(),
            to,
            term: core.term(),
            payload: Payload::AppendRequest(AppendRequest {
                prev_log_index,
                prev_log_term: core.log().term_at(prev_log_index),
                entries,
                leader_commit: core.commit_index,
            }),
        })
    }

    /// Entries from `next`, at most `max_entries_per_msg` of them and no more
    /// command bytes than `max_bytes_per_msg`, but always at least one
    /// (§10.2.2: batching, capped so heartbeats stay frequent).
    fn batch(core: &Core, next: u64) -> Vec<Entry> {
        let end =
            (next + core.config.max_entries_per_msg).saturating_sub(1).min(core.log().last_index());
        let mut bytes = 0_u64;
        let mut entries = Vec::new();
        for entry in core.log().slice(next, end) {
            bytes = bytes.saturating_add(entry.payload.command_len());
            if !entries.is_empty() && bytes > core.config.max_bytes_per_msg {
                break;
            }
            entries.push(entry.clone());
        }
        entries
    }

    pub(super) fn handle_append_response(
        &mut self,
        core: &mut Core,
        from: NodeId,
        resp: AppendResponse,
    ) -> StepResult {
        if !core.effective_config().is_member(from) {
            return StepResult::none();
        }
        let Some(progress) = self.progress.get_mut(&from) else { return StepResult::none() };

        // Figure 3.1, Leaders: if AppendEntries fails because of log
        // inconsistency, decrement nextIndex and retry (§3.5).
        if !resp.success {
            progress.reject(resp.last_log_index);
            return StepResult::stay(self.send_append_to(core, from, Heartbeat::Send));
        }

        // Figure 3.1, Leaders: if successful, update nextIndex and matchIndex (§3.5).
        progress.acknowledge(resp.last_log_index, core.config.pipelining);
        let (effects, should_step_down) = self.maybe_commit(core);
        if should_step_down {
            return StepResult::to_follower(None, effects);
        }
        let effects = effects.merge(self.send_append_to(core, from, Heartbeat::Skip));
        StepResult::stay(effects.merge(self.timeout_now_if_caught_up(core)))
    }

    /// Probe a follower with appends in flight by an empty append behind them, as etcd's `handleHeartbeatResponse` does.
    pub(super) fn handle_heartbeat_response(&mut self, core: &Core, from: NodeId) -> StepResult {
        let in_flight = self.progress.get(&from).is_some_and(|progress| {
            matches!(&progress.state, ProgressState::Replicate { inflight } if !inflight.is_empty())
        });
        if !in_flight {
            return StepResult::none();
        }
        StepResult::stay(self.send_append_to(core, from, Heartbeat::Append))
    }

    /// Move a follower out of snapshot state once its transfer ends (§5.1.3:
    /// the leader side of `InstallSnapshot`).
    pub(crate) fn report_snapshot(&mut self, to: NodeId, outcome: SnapshotOutcome) {
        if let Some(progress) = self.progress.get_mut(&to) {
            progress.snapshot_reported(outcome);
        }
    }

    pub(super) fn handle_install_snapshot_response(
        &mut self,
        core: &mut Core,
        from: NodeId,
        resp: InstallSnapshotResponse,
    ) -> StepResult {
        if !core.effective_config().is_member(from) {
            return StepResult::none();
        }
        let Some(progress) = self.progress.get_mut(&from) else { return StepResult::none() };

        // An installed snapshot replicates everything through its last index (Figure 5.3).
        progress.snapshot_answered(resp.last_included_index, resp.success);
        if !resp.success {
            return StepResult::none();
        }

        let (effects, should_step_down) = self.maybe_commit(core);
        if should_step_down {
            return StepResult::to_follower(None, effects);
        }
        StepResult::stay(effects.merge(self.send_append_to(core, from, Heartbeat::Send)))
    }
}
