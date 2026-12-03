//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Durable Raft state over the BasisDB WAL.
//!
//! Each record stores the hard state plus only the changed log suffix. Compaction appends a
//! small record naming the snapshot the log now starts after, with no entries. Recovery finds
//! the last one, starts the log there, and replays every record over it, skipping entries the
//! snapshot covers. Once a compaction is synced, the sealed segments that hold only entries it
//! covers are deleted, oldest first, so the WAL never rewrites what it keeps.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use basisdb_wal::{RecordKind, Wal, WalError, WalOptions};
use dedalus_raft::raft::{Entry, Persistent};
use dedalus_raft::{Configuration, LogIndex, NodeId, Term};
use fs_err as fs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

const RAFT_STATE_KIND: u16 = 1;
const RAFT_COMPACTION_KIND: u16 = 2;

#[derive(Debug, Error)]
pub(crate) enum StoreError {
    #[error(transparent)]
    Wal(#[from] WalError),
    #[error("Raft store directory I/O failed")]
    Io(#[from] io::Error),
    #[error("failed to encode Raft persistent state")]
    Encode(#[source] postcard::Error),
    #[error("failed to decode Raft persistent state")]
    Decode(#[source] postcard::Error),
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
    bootstrap_config: Configuration,
    truncate_after: LogIndex,
    entries: Vec<Entry>,
}

/// The snapshot a compacted log starts after, and the hard state when it was taken.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Compaction {
    term: u64,
    voted_for: Option<NodeId>,
    bootstrap_config: Configuration,
    index: LogIndex,
    index_term: Term,
    config: Configuration,
}

/// What one write adds to the WAL: a compaction when the snapshot moved, then the changed suffix.
pub(crate) struct Record {
    compaction: Option<Compaction>,
    delta: PersistentDelta,
}

/// The Raft state the WAL holds once every staged record is written.
pub(crate) struct Staged {
    durable: Persistent,
}

/// The WAL that staged records are written to, in the order they were staged.
pub(crate) struct RaftWal {
    wal: Wal,
    delta_kind: RecordKind,
    compaction_kind: RecordKind,
    /// The highest entry index each segment holds, so a compaction knows which segments it covers.
    highest: BTreeMap<u64, LogIndex>,
    #[cfg(test)]
    faults: Option<std::sync::mpsc::Receiver<WalFault>>,
}

#[cfg(test)]
pub(crate) enum WalFault {
    Append(WalError),
    Sync(WalError),
}

pub(crate) struct RaftStore {
    staged: Staged,
    wal: RaftWal,
}

impl RaftStore {
    #[cfg(test)]
    pub(crate) fn open(dir: &Path, initial: Persistent) -> Result<Self, StoreError> {
        Self::open_with(dir, initial, WalOptions::default())
    }

    /// Open with the WAL's segment size and limits, which tests shrink to reach segment drops.
    #[cfg(test)]
    pub(crate) fn open_with(
        dir: &Path,
        initial: Persistent,
        options: WalOptions,
    ) -> Result<Self, StoreError> {
        Self::open_key(dir, initial, options, None)
    }

    pub(crate) fn open_encrypted(
        dir: &Path,
        initial: Persistent,
        key: Option<&basisdb_crypto::ClusterKey>,
    ) -> Result<Self, StoreError> {
        Self::open_key(dir, initial, WalOptions::default(), key)
    }

    fn open_key(
        dir: &Path,
        initial: Persistent,
        options: WalOptions,
        key: Option<&basisdb_crypto::ClusterKey>,
    ) -> Result<Self, StoreError> {
        let dir = std::path::absolute(dir)?;
        let wal = if let Some(key) = key {
            Wal::open_encrypted(dir, options, key.clone())?
        } else {
            Wal::open(dir, options)?
        };
        let delta_kind = RecordKind::new(RAFT_STATE_KIND)?;
        let compaction_kind = RecordKind::new(RAFT_COMPACTION_KIND)?;
        let mut wal = RaftWal {
            wal,
            delta_kind,
            compaction_kind,
            highest: BTreeMap::new(),
            #[cfg(test)]
            faults: None,
        };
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
        let moved = current.log.snapshot_index() != self.durable.log.snapshot_index();
        let compaction = moved.then(|| Compaction::of(current));
        if let Some(compaction) = &compaction {
            compaction.start(&mut self.durable);
            compaction.hard_state(&mut self.durable)?;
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
        apply_delta(&mut self.durable, delta.clone(), 0)?;
        Ok(Record { compaction, delta })
    }
}

impl Compaction {
    fn of(current: &Persistent) -> Self {
        let index = current.log.snapshot_index();
        let config = current.log.config_at(index).unwrap_or(&current.bootstrap_config).clone();
        Self {
            term: current.term,
            voted_for: current.voted_for,
            bootstrap_config: current.bootstrap_config.clone(),
            index,
            index_term: current.log.snapshot_term(),
            config,
        }
    }

    /// Start the log after this snapshot, keeping the entries after it if the log holds the
    /// snapshot's last entry (Figure 5.3, steps 6 and 7).
    fn start(&self, state: &mut Persistent) {
        state.log.install_snapshot(self.index, self.index_term, self.config.clone());
    }

    fn hard_state(&self, state: &mut Persistent) -> Result<(), StoreError> {
        if self.term < state.term {
            return Err(StoreError::TermRegression { previous: state.term, next: self.term });
        }
        state.term = self.term;
        state.voted_for = self.voted_for;
        state.bootstrap_config = self.bootstrap_config.clone();
        Ok(())
    }
}

impl RaftWal {
    #[cfg(test)]
    pub(crate) fn install_faults(&mut self) -> std::sync::mpsc::Sender<WalFault> {
        let (sender, faults) = std::sync::mpsc::channel();
        self.faults = Some(faults);
        sender
    }

    /// §3.8: the record's term, vote and entries are on stable storage before this returns.
    pub(crate) fn write(&mut self, record: &Record) -> Result<(), StoreError> {
        self.write_all(std::slice::from_ref(record))
    }

    /// Write records in staged order with one sync: group commit (§10.2.1). A synced
    /// compaction then deletes the segments it covers.
    pub(crate) fn write_all(&mut self, records: &[Record]) -> Result<(), StoreError> {
        #[cfg(test)]
        let sync_error = match self.faults.as_ref().and_then(|faults| faults.try_recv().ok()) {
            Some(WalFault::Append(error)) => return Err(error.into()),
            Some(WalFault::Sync(error)) => Some(error),
            None => None,
        };
        let mut compacted = None;
        for Record { compaction, delta } in records {
            if let Some(compaction) = compaction {
                let encoded = postcard::to_stdvec(compaction).map_err(StoreError::Encode)?;
                let lsn = self.wal.append(self.compaction_kind, encoded)?;
                compacted = Some((compaction.index, lsn.segment_id));
            }
            let encoded = postcard::to_stdvec(delta).map_err(StoreError::Encode)?;
            let lsn = self.wal.append(self.delta_kind, encoded)?;
            self.note(lsn.segment_id, delta);
        }
        #[cfg(test)]
        if let Some(error) = sync_error {
            return Err(error.into());
        }
        self.wal.sync()?;
        if let Some((index, segment)) = compacted {
            self.drop_covered(index, segment)?;
        }
        Ok(())
    }

    fn note(&mut self, segment: u64, delta: &PersistentDelta) {
        let top = delta.entries.last().map_or(0, |entry| entry.index);
        let highest = self.highest.entry(segment).or_default();
        *highest = (*highest).max(top);
    }

    /// Delete the oldest segments, up to the one holding the compaction, whose entries the
    /// snapshot through `index` covers. Recovery starts at the last compaction and skips covered
    /// entries, so it never needs them, and a later truncation never reaches below `index`.
    fn drop_covered(&mut self, index: LogIndex, segment: u64) -> Result<(), StoreError> {
        let keep = self
            .highest
            .iter()
            .find(|(id, highest)| **id >= segment || **highest > index)
            .map_or(segment, |(id, _)| *id);
        self.wal.drop_before(keep)?;
        self.highest.retain(|id, _| *id >= keep);
        Ok(())
    }

    /// Start the log after the last compaction, then replay every record in order over it.
    fn recover(&mut self, mut durable: Persistent) -> Result<Persistent, StoreError> {
        let mut last = None;
        for stored in self.wal.records()? {
            let stored = stored?;
            if stored.record.kind == self.compaction_kind {
                last = Some(decode::<Compaction>(&stored.record.payload)?);
            }
        }
        let floor = last.map_or(0, |compaction| {
            compaction.start(&mut durable);
            compaction.index
        });
        let mut highest = BTreeMap::new();
        for stored in self.wal.records()? {
            let stored = stored?;
            let payload = &stored.record.payload;
            if stored.record.kind == self.compaction_kind {
                decode::<Compaction>(payload)?.hard_state(&mut durable)?;
            } else if stored.record.kind == self.delta_kind {
                let delta: PersistentDelta = decode(payload)?;
                let top = delta.entries.last().map_or(0, |entry| entry.index);
                let seen = highest.entry(stored.lsn.segment_id).or_insert(0);
                *seen = top.max(*seen);
                apply_delta(&mut durable, delta, floor)?;
            } else {
                return Err(StoreError::UnexpectedKind { found: stored.record.kind.get() });
            }
        }
        self.highest = highest;
        Ok(durable)
    }
}

fn decode<T: for<'de> Deserialize<'de>>(payload: &[u8]) -> Result<T, StoreError> {
    postcard::from_bytes(payload).map_err(StoreError::Decode)
}

#[cfg(test)]
pub(crate) fn find_wal_entry(
    wal: &Wal,
    index: LogIndex,
) -> Result<Option<basisdb_wal::Lsn>, StoreError> {
    for stored in wal.records()? {
        let stored = stored?;
        if stored.record.kind.get() == RAFT_STATE_KIND {
            let delta: PersistentDelta = decode(&stored.record.payload)?;
            if delta.entries.iter().any(|entry| entry.index == index) {
                return Ok(Some(stored.lsn));
            }
        }
    }
    Ok(None)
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

/// Apply a delta over a log that starts after `floor`, skipping the entries the snapshot covers.
/// A truncation at or below the snapshot clears the entries after it.
fn apply_delta(
    state: &mut Persistent,
    delta: PersistentDelta,
    floor: LogIndex,
) -> Result<(), StoreError> {
    if delta.term < state.term {
        return Err(StoreError::TermRegression { previous: state.term, next: delta.term });
    }
    let last_index = state.log.last_index();
    if delta.truncate_after > last_index {
        return Err(StoreError::InvalidTruncation { index: delta.truncate_after, last_index });
    }
    state.log.truncate_after(delta.truncate_after);
    for entry in delta.entries.into_iter().filter(|entry| entry.index > floor) {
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
