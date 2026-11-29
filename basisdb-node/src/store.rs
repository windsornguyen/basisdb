//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Durable Raft state over the BasisDB WAL.
//!
//! Each record stores the hard state plus only the changed log suffix. Recovery
//! replays those deltas into the exact `Persistent` value consumed by Raft.
//! Compaction moves the snapshot index, which no delta can express, so the
//! store writes a fresh WAL holding one full base record and swaps it in.

use std::io;
use std::path::{Path, PathBuf};

use basisdb_raft::raft::{Entry, Persistent};
use basisdb_raft::{LogIndex, NodeId};
use basisdb_wal::{RecordKind, Wal, WalError, WalOptions};
use fs_err as fs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

const RAFT_STATE_KIND: u16 = 1;
const RAFT_BASE_KIND: u16 = 2;
const NEXT_EXTENSION: &str = "next";
const OLD_EXTENSION: &str = "old";

#[derive(Debug, Error)]
pub(crate) enum StoreError {
    #[error(transparent)]
    Wal(#[from] WalError),
    #[error("Raft store directory I/O failed")]
    Io(#[from] io::Error),
    #[error("Raft directory {dir} has no parent directory")]
    NoParent { dir: PathBuf },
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
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistentDelta {
    term: u64,
    voted_for: Option<NodeId>,
    bootstrap_config: basisdb_raft::Configuration,
    truncate_after: LogIndex,
    entries: Vec<Entry>,
}

pub(crate) struct RaftStore {
    dir: PathBuf,
    wal: Wal,
    delta_kind: RecordKind,
    base_kind: RecordKind,
    /// What `recover` would rebuild from the WAL, kept equal by replaying each saved delta.
    durable: Persistent,
}

impl RaftStore {
    pub(crate) fn open(dir: &Path, initial: Persistent) -> Result<Self, StoreError> {
        let dir = std::path::absolute(dir)?;
        finish_swap(&dir)?;
        let wal = Wal::open(&dir, WalOptions::default())?;
        let delta_kind = RecordKind::new(RAFT_STATE_KIND)?;
        let base_kind = RecordKind::new(RAFT_BASE_KIND)?;
        let mut store = Self { dir, wal, delta_kind, base_kind, durable: initial };
        store.recover()?;
        Ok(store)
    }

    pub(crate) fn persistent(&self) -> &Persistent {
        &self.durable
    }

    pub(crate) fn save(&mut self, current: &Persistent) -> Result<(), StoreError> {
        if current.log.snapshot_index() == self.durable.log.snapshot_index() {
            self.append_delta(current)
        } else {
            self.swap_in_base(current)
        }
    }

    fn append_delta(&mut self, current: &Persistent) -> Result<(), StoreError> {
        let truncate_after = common_prefix(&self.durable, current);
        let entries = current.log.slice(truncate_after + 1, current.log.last_index()).to_vec();
        let delta = PersistentDelta {
            term: current.term,
            voted_for: current.voted_for,
            bootstrap_config: current.bootstrap_config.clone(),
            truncate_after,
            entries,
        };
        let encoded = serde_json::to_vec(&delta).map_err(StoreError::Encode)?;
        self.wal.append(self.delta_kind, encoded)?;
        // §3.8: term, vote and new entries are on stable storage before `save` returns.
        self.wal.sync()?;
        apply_delta(&mut self.durable, delta)
    }

    /// Swap in a WAL holding `current` as one base record; `finish_swap` settles a crash midway.
    fn swap_in_base(&mut self, current: &Persistent) -> Result<(), StoreError> {
        let next = self.dir.with_extension(NEXT_EXTENSION);
        let old = self.dir.with_extension(OLD_EXTENSION);
        let encoded = serde_json::to_vec(current).map_err(StoreError::Encode)?;
        let mut base = Wal::open(&next, WalOptions::default())?;
        base.append(self.base_kind, encoded)?;
        base.sync()?;
        drop(base);
        fs::rename(&self.dir, &old)?;
        fs::rename(&next, &self.dir)?;
        sync_parent(&self.dir)?;
        // Each directory has its own LOCK file, so the old WAL can stay open until replaced.
        self.wal = Wal::open(&self.dir, WalOptions::default())?;
        fs::remove_dir_all(&old)?;
        self.durable = current.clone();
        Ok(())
    }

    fn recover(&mut self) -> Result<(), StoreError> {
        for stored in self.wal.records()? {
            let stored = stored?;
            let payload = &stored.record.payload;
            if stored.record.kind == self.base_kind {
                self.durable = serde_json::from_slice(payload).map_err(StoreError::Decode)?;
            } else if stored.record.kind == self.delta_kind {
                let delta = serde_json::from_slice(payload).map_err(StoreError::Decode)?;
                apply_delta(&mut self.durable, delta)?;
            } else {
                return Err(StoreError::UnexpectedKind { found: stored.record.kind.get() });
            }
        }
        Ok(())
    }
}

/// Settle the directories a crash during `swap_in_base` can leave behind.
fn finish_swap(dir: &Path) -> Result<(), StoreError> {
    let next = dir.with_extension(NEXT_EXTENSION);
    if fs::exists(&next)? {
        if fs::exists(dir)? {
            fs::remove_dir_all(&next)?;
        } else {
            fs::rename(&next, dir)?;
            sync_parent(dir)?;
        }
    }
    let old = dir.with_extension(OLD_EXTENSION);
    if fs::exists(&old)? {
        fs::remove_dir_all(&old)?;
    }
    Ok(())
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

fn sync_parent(dir: &Path) -> Result<(), StoreError> {
    let parent = dir.parent().ok_or_else(|| StoreError::NoParent { dir: dir.to_path_buf() })?;
    sync_dir(parent)?;
    Ok(())
}

fn common_prefix(durable: &Persistent, current: &Persistent) -> LogIndex {
    let floor = durable.log.snapshot_index().max(current.log.snapshot_index());
    let mut index = durable.log.last_index().min(current.log.last_index());
    while index > floor && durable.log.term_at(index) != current.log.term_at(index) {
        index -= 1;
    }
    index
}

fn apply_delta(state: &mut Persistent, delta: PersistentDelta) -> Result<(), StoreError> {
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
