//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Replication progress of one follower, as the leader tracks it: Figure
//! 3.1's `nextIndex` and `matchIndex` (§3.5), with pipelining (§10.2.2).
//!
//! Modeled on etcd's `tracker.Progress`. A follower is probed with one append
//! at a time until an acknowledgment shows where its log matches the leader's.
//! It is then replicated to with a window of pipelined appends, or sent a
//! snapshot when the entries it needs are compacted.

use std::collections::VecDeque;

use super::event::SnapshotOutcome;
use crate::LogIndex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProgressState {
    /// One append in flight until a response or heartbeat unpauses it.
    Probe { paused: bool },
    /// The last index of each unacknowledged append.
    Replicate { inflight: VecDeque<LogIndex> },
    /// One snapshot in flight until its transfer is reported or answered.
    Snapshot { index: LogIndex },
}

#[derive(Debug, Clone)]
pub(crate) struct Progress {
    pub(crate) match_index: LogIndex,
    pub(crate) next_index: LogIndex,
    pub(crate) state: ProgressState,
}

impl Progress {
    pub(crate) fn new(next_index: LogIndex) -> Self {
        Self { match_index: 0, next_index, state: ProgressState::Probe { paused: false } }
    }

    pub(crate) fn probe(&mut self) {
        self.state = ProgressState::Probe { paused: false };
    }

    /// Record a successful append up to `index`.
    pub(crate) fn acknowledge(&mut self, index: LogIndex, pipelining: bool) {
        // Figure 3.1, leader state: matchIndex increases monotonically, so a
        // reordered ack cannot lower it.
        self.match_index = self.match_index.max(index);
        self.next_index = self.next_index.max(self.match_index + 1);
        match &mut self.state {
            ProgressState::Replicate { inflight } => {
                let match_index = self.match_index;
                inflight.retain(|&last| last > match_index);
            }
            ProgressState::Probe { .. } if pipelining => {
                self.state = ProgressState::Replicate { inflight: VecDeque::new() };
            }
            ProgressState::Probe { .. } => self.probe(),
            ProgressState::Snapshot { index, .. } if self.match_index >= *index => self.probe(),
            ProgressState::Snapshot { .. } => {}
        }
    }

    /// Record a rejected append whose follower log ends at `hint`.
    pub(crate) fn reject(&mut self, hint: LogIndex) {
        // The rejected append predates the snapshot, so only the snapshot's outcome moves this peer.
        if matches!(self.state, ProgressState::Snapshot { .. }) {
            return;
        }
        // §3.5: decrement nextIndex and retry; the follower's log length lets
        // it skip many entries at once (§4.2.1), never below matchIndex + 1.
        self.next_index = (hint + 1).max(self.match_index + 1);
        self.probe();
    }

    /// Record a follower's answer to a snapshot that ends at `index`.
    pub(crate) fn snapshot_answered(&mut self, index: LogIndex, success: bool) {
        if success {
            self.match_index = self.match_index.max(index);
        }
        self.next_index = self.match_index + 1;
        self.probe();
    }

    /// Leave snapshot state once the transfer ends. Both outcomes probe paused until the next
    /// heartbeat, as etcd does: a delivered snapshot is assumed installed, so a lost
    /// `InstallSnapshotResponse` cannot pin the peer here, and a failed one is sent again.
    pub(crate) fn snapshot_reported(&mut self, outcome: SnapshotOutcome) {
        let ProgressState::Snapshot { index } = self.state else { return };
        if outcome == SnapshotOutcome::Delivered {
            self.next_index = self.next_index.max(self.match_index + 1).max(index + 1);
        }
        self.state = ProgressState::Probe { paused: true };
    }

    pub(crate) fn heartbeat(&mut self) {
        if let ProgressState::Probe { paused } = &mut self.state {
            *paused = false;
        }
    }
}
