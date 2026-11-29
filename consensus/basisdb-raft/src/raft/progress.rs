//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Replication progress of one follower, as the leader tracks it (§10.2.2).
//!
//! Modeled on etcd's `tracker.Progress`. A follower is probed with one append
//! at a time until an acknowledgment shows where its log matches the leader's.
//! It is then replicated to with a window of pipelined appends, or sent a
//! snapshot when the entries it needs are compacted.

use std::collections::VecDeque;

use crate::LogIndex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProgressState {
    /// One append in flight until a response or heartbeat unpauses it.
    Probe { paused: bool },
    /// The last index of each unacknowledged append.
    Replicate { inflight: VecDeque<LogIndex> },
    /// Paused until an `InstallSnapshotResponse` or the deadline tick.
    Snapshot { index: LogIndex, deadline: u64 },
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

    /// Give up on a snapshot whose deadline passed.
    pub(crate) fn tick(&mut self, ticks: u64) {
        if let ProgressState::Snapshot { deadline, .. } = self.state
            && ticks >= deadline
        {
            self.probe();
        }
    }

    pub(crate) fn heartbeat(&mut self) {
        if let ProgressState::Probe { paused } = &mut self.state {
            *paused = false;
        }
    }
}
