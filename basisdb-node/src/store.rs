//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The records that make one range's Raft state durable.
//!
//! Each delta stores the hard state plus only the changed log suffix. Recovery
//! replays those deltas into the exact `Persistent` value consumed by Raft.
//! Compaction moves the snapshot index, which no delta can express, so the
//! range writes one full base record instead.

use std::io;
use std::path::{Path, PathBuf};

use basisdb_wal::WalError;
use dedalus_raft::raft::{Entry, Persistent};
use dedalus_raft::{LogIndex, NodeId};
use fs_err as fs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::range::RangeId;

#[derive(Debug, Error)]
pub(crate) enum StoreError {
    #[error(transparent)]
    Wal(#[from] WalError),
    #[error("Raft store directory I/O failed")]
    Io(#[from] io::Error),
    #[error("failed to encode Raft persistent state")]
    Encode(#[source] serde_json::Error),
    #[error("failed to decode Raft persistent state")]
    Decode(#[source] serde_json::Error),
    #[error("unexpected WAL record kind {found}")]
    UnexpectedKind { found: u16 },
    #[error("Raft WAL term regressed from {previous} to {next}")]
    TermRegression { previous: u64, next: u64 },
    #[error("Raft WAL truncation index {index} exceeds durable log end {last_index}")]
    InvalidTruncation { index: LogIndex, last_index: LogIndex },
    #[error("Raft WAL entry index {found} is not the expected index {expected}")]
    NoncontiguousEntry { expected: LogIndex, found: LogIndex },
    #[error("node WAL record of {len} bytes is too short to name its range")]
    ShortRecord { len: usize },
    #[error("the node WAL holds range {range}, which cluster.split_keys does not configure")]
    UnknownRange { range: RangeId },
    #[error("an earlier node WAL write failed, so no later one can be made durable")]
    Failed,
    #[error(
        "{} holds a retired per-range Raft WAL from before the node WAL; finish the rejoin or \
         recover on the release that wrote it, or delete it",
        dir.display()
    )]
    LegacyStale { dir: PathBuf },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistentDelta {
    term: u64,
    voted_for: Option<NodeId>,
    bootstrap_config: dedalus_raft::Configuration,
    truncate_after: LogIndex,
    entries: Vec<Entry>,
}

/// What one write adds to the WAL: the changed log suffix, or after compaction a full base.
pub(crate) enum Record {
    Delta(PersistentDelta),
    Base(Box<Persistent>),
}

/// The Raft state the WAL holds once every staged record is written.
pub(crate) struct Staged {
    durable: Persistent,
}

impl Staged {
    pub(crate) fn new(durable: Persistent) -> Self {
        Self { durable }
    }

    pub(crate) fn persistent(&self) -> &Persistent {
        &self.durable
    }

    /// Bring the staged state to `current` as one full base, which needs no earlier record.
    pub(crate) fn rebase(&mut self, current: &Persistent) -> Record {
        self.durable = current.clone();
        Record::Base(Box::new(current.clone()))
    }

    /// Bring the staged state to `current` and return the record that brings the WAL there.
    pub(crate) fn stage(&mut self, current: &Persistent) -> Result<Record, StoreError> {
        if current.log.snapshot_index() != self.durable.log.snapshot_index() {
            self.durable = current.clone();
            return Ok(Record::Base(Box::new(current.clone())));
        }
        let truncate_after = common_prefix(&self.durable, current);
        let entries = current.log.slice(truncate_after + 1, current.log.last_index()).to_vec();
        let delta = PersistentDelta {
            term: current.term,
            voted_for: current.voted_for,
            bootstrap_config: current.bootstrap_config.clone(),
            truncate_after,
            entries,
        };
        apply_delta(&mut self.durable, delta.clone())?;
        Ok(Record::Delta(delta))
    }
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

fn common_prefix(durable: &Persistent, current: &Persistent) -> LogIndex {
    let floor = durable.log.snapshot_index().max(current.log.snapshot_index());
    let mut index = durable.log.last_index().min(current.log.last_index());
    while index > floor && durable.log.term_at(index) != current.log.term_at(index) {
        index -= 1;
    }
    index
}

pub(crate) fn apply_delta(
    state: &mut Persistent,
    delta: PersistentDelta,
) -> Result<(), StoreError> {
    if delta.term < state.term {
        return Err(StoreError::TermRegression { previous: state.term, next: delta.term });
    }
    let last_index = state.log.last_index();
    if delta.truncate_after > last_index {
        return Err(StoreError::InvalidTruncation { index: delta.truncate_after, last_index });
    }
    state.log.truncate_after(delta.truncate_after);
    for entry in delta.entries {
        let expected = state.log.last_index() + 1;
        if entry.index != expected {
            return Err(StoreError::NoncontiguousEntry { expected, found: entry.index });
        }
        state.log.append(entry);
    }
    state.term = delta.term;
    state.voted_for = delta.voted_for;
    state.bootstrap_config = delta.bootstrap_config;
    Ok(())
}
