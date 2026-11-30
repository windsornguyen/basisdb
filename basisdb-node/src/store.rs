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

use basisdb_wal::{RecordKind, Wal, WalError, WalOptions};
use dedalus_raft::raft::{Entry, Persistent};
use dedalus_raft::{LogIndex, NodeId};
use fs_err as fs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Delta and base records of earlier versions, whose state is JSON.
const JSON_KINDS: [u16; 2] = [1, 2];
const RAFT_STATE_KIND: u16 = 3;
const RAFT_BASE_KIND: u16 = 4;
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
    Encode(#[source] postcard::Error),
    #[error("failed to decode Raft persistent state")]
    Decode(#[source] postcard::Error),
    #[error(
        "WAL record kind {found} holds Raft state as JSON, written by an earlier version; \
         this version reads only the binary format"
    )]
    JsonRecord { found: u16 },
    #[error("unexpected WAL record kind {found}")]
    UnexpectedKind { found: u16 },
    #[error("Raft WAL term regressed from {previous} to {next}")]
    TermRegression { previous: u64, next: u64 },
    #[error("Raft WAL truncation index {index} exceeds durable log end {last_index}")]
    InvalidTruncation { index: LogIndex, last_index: LogIndex },
    #[error("Raft WAL entry index {found} is not the expected index {expected}")]
    NoncontiguousEntry { expected: LogIndex, found: LogIndex },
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

/// The WAL that staged records are written to, in the order they were staged.
pub(crate) struct RaftWal {
    dir: PathBuf,
    wal: Wal,
    delta_kind: RecordKind,
    base_kind: RecordKind,
}

pub(crate) struct RaftStore {
    staged: Staged,
    wal: RaftWal,
}

impl RaftStore {
    pub(crate) fn open(dir: &Path, initial: Persistent) -> Result<Self, StoreError> {
        let dir = std::path::absolute(dir)?;
        finish_swap(&dir)?;
        let wal = Wal::open(&dir, WalOptions::default())?;
        let delta_kind = RecordKind::new(RAFT_STATE_KIND)?;
        let base_kind = RecordKind::new(RAFT_BASE_KIND)?;
        let wal = RaftWal { dir, wal, delta_kind, base_kind };
        let durable = wal.recover(initial)?;
        Ok(Self { staged: Staged { durable }, wal })
    }

    pub(crate) fn persistent(&self) -> &Persistent {
        &self.staged.durable
    }

    pub(crate) fn save(&mut self, current: &Persistent) -> Result<(), StoreError> {
        let record = self.staged.stage(current)?;
        self.wal.write(&record)
    }

    pub(crate) fn split(self) -> (Staged, RaftWal) {
        (self.staged, self.wal)
    }
}

impl Staged {
    pub(crate) fn persistent(&self) -> &Persistent {
        &self.durable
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

impl RaftWal {
    /// §3.8: the record's term, vote and entries are on stable storage before this returns.
    pub(crate) fn write(&mut self, record: &Record) -> Result<(), StoreError> {
        self.write_all(std::slice::from_ref(record))
    }

    /// Write records in staged order with one sync for every delta: group commit (§10.2.1).
    pub(crate) fn write_all(&mut self, records: &[Record]) -> Result<(), StoreError> {
        let mut unsynced = false;
        for record in records {
            match record {
                Record::Delta(delta) => {
                    let encoded = postcard::to_stdvec(delta).map_err(StoreError::Encode)?;
                    self.wal.append(self.delta_kind, encoded)?;
                    unsynced = true;
                }
                // A base holds every delta staged before it, so those need no sync of their own.
                Record::Base(base) => {
                    self.swap_in_base(base)?;
                    unsynced = false;
                }
            }
        }
        if unsynced {
            self.wal.sync()?;
        }
        Ok(())
    }

    /// Swap in a WAL holding `current` as a base record and then one delta per entry after its
    /// snapshot, so no record outgrows a segment. `finish_swap` settles a crash midway.
    fn swap_in_base(&mut self, current: &Persistent) -> Result<(), StoreError> {
        let next = self.dir.with_extension(NEXT_EXTENSION);
        let old = self.dir.with_extension(OLD_EXTENSION);
        let snapshot = current.log.snapshot_index();
        let mut compacted = current.clone();
        compacted.log.truncate_after(snapshot);
        let encoded = postcard::to_stdvec(&compacted).map_err(StoreError::Encode)?;
        let mut base = Wal::open(&next, WalOptions::default())?;
        base.append(self.base_kind, encoded)?;
        for entry in current.log.slice(snapshot + 1, current.log.last_index()) {
            let delta = PersistentDelta {
                term: current.term,
                voted_for: current.voted_for,
                bootstrap_config: current.bootstrap_config.clone(),
                truncate_after: entry.index - 1,
                entries: vec![entry.clone()],
            };
            base.append(self.delta_kind, postcard::to_stdvec(&delta).map_err(StoreError::Encode)?)?;
        }
        base.sync()?;
        drop(base);
        fs::rename(&self.dir, &old)?;
        fs::rename(&next, &self.dir)?;
        sync_parent(&self.dir)?;
        // Each directory has its own LOCK file, so the old WAL can stay open until replaced.
        self.wal = Wal::open(&self.dir, WalOptions::default())?;
        fs::remove_dir_all(&old)?;
        Ok(())
    }

    fn recover(&self, mut durable: Persistent) -> Result<Persistent, StoreError> {
        for stored in self.wal.records()? {
            let stored = stored?;
            let payload = &stored.record.payload;
            if stored.record.kind == self.base_kind {
                durable = postcard::from_bytes(payload).map_err(StoreError::Decode)?;
            } else if stored.record.kind == self.delta_kind {
                let delta = postcard::from_bytes(payload).map_err(StoreError::Decode)?;
                apply_delta(&mut durable, delta)?;
            } else if JSON_KINDS.contains(&stored.record.kind.get()) {
                return Err(StoreError::JsonRecord { found: stored.record.kind.get() });
            } else {
                return Err(StoreError::UnexpectedKind { found: stored.record.kind.get() });
            }
        }
        Ok(durable)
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
