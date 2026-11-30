//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The node's one WAL, which holds the Raft state of every range it hosts.
//!
//! Each record names its range ahead of the delta or base it carries. A range
//! queues its records and takes the writer lock; whoever holds the lock writes
//! every range's queued records and syncs them once, so ranges share each
//! fsync (§10.2.1, group commit). A base replaces its range's state, so a
//! segment is dead once every range's state starts in a later one, and is
//! deleted then. Once the log holds more than twice the bytes every range's
//! state needs, the ranges pinning its oldest segment are asked to write a
//! fresh base, so an idle range never pins the log and rebasing never writes
//! more than the garbage it frees.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use basisdb_wal::{Lsn, RecordKind, StoredRecord, Wal, WalOptions};
use dedalus_raft::raft::Persistent;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::range::RangeId;
use crate::store::{Record, StoreError, apply_delta};

const DELTA_KIND: u16 = 3;
const BASE_KIND: u16 = 4;
const RANGE_PREFIX: usize = 8;
/// The WAL's own header ahead of every record's payload.
const HEADER_BYTES: u64 = 32;
/// The log span, as a multiple of the bytes every range's state needs, past which bases are asked.
const SPAN_PER_LIVE: u64 = 2;
/// Segments the log must span before any base is asked, so rebasing frees at least one.
const MIN_SPAN_SEGMENTS: u64 = 2;

pub(crate) struct NodeWal {
    queue: StdMutex<Queue>,
    writer: StdMutex<Writer>,
}

/// Records encoded and waiting for the next writer, numbered in queue order.
#[derive(Default)]
struct Queue {
    queued: u64,
    pending: Vec<Encoded>,
}

struct Encoded {
    range: RangeId,
    kind: RecordKind,
    payload: Vec<u8>,
}

struct Writer {
    wal: Wal,
    /// The number of the last queued record on stable storage.
    synced: u64,
    failed: bool,
    /// Bytes of every record ever appended, the position the next one starts at.
    written: u64,
    segment_size: u64,
    ranges: BTreeMap<RangeId, Tracked>,
}

#[derive(Default)]
struct Tracked {
    /// The oldest segment the range's state needs: its latest base's, or its first delta's.
    starts_in: Option<u64>,
    /// Where that record starts, in bytes written.
    starts_at: u64,
    /// Bytes of the range's records from that one on.
    live: u64,
    rebase: Arc<AtomicBool>,
    /// Set from asking for a base until one is written, so one lag asks once.
    asked: bool,
}

/// One range's handle on the node WAL.
#[derive(Clone)]
pub(crate) struct RangeWal {
    range: RangeId,
    wal: Arc<NodeWal>,
    rebase: Arc<AtomicBool>,
    turns: Arc<AsyncMutex<()>>,
}

/// A range's turn to write, taken before a write is handed to another thread, so a flush at
/// shutdown never overtakes a write its stopped writer task left running.
pub(crate) struct Turn {
    _held: OwnedMutexGuard<()>,
}

impl RangeWal {
    /// §3.8: every record is on stable storage, after every one written before it, on return.
    pub(crate) fn write(&self, _turn: &Turn, records: &[Record]) -> Result<(), StoreError> {
        self.wal.commit(self.range, records)
    }

    /// Wait for every earlier write of this range to finish, then hold its turn.
    pub(crate) async fn turn(&self) -> Turn {
        Turn { _held: self.turns.clone().lock_owned().await }
    }

    #[cfg(test)]
    pub(crate) fn turn_blocking(&self) -> Turn {
        Turn { _held: self.turns.clone().blocking_lock_owned() }
    }

    /// Whether the WAL asked this range for a fresh base, which the next step must stage.
    pub(crate) fn take_rebase(&self) -> bool {
        self.rebase.load(Ordering::Acquire) && self.rebase.swap(false, Ordering::AcqRel)
    }

    #[cfg(test)]
    pub(crate) fn ask_rebase(&self) {
        self.rebase.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn rebase_asked(&self) -> bool {
        self.rebase.load(Ordering::Acquire)
    }
}

impl NodeWal {
    /// Open the WAL at `dir` and replay each range's records onto its `initial` state.
    pub(crate) fn open(
        dir: &Path,
        options: WalOptions,
        mut states: BTreeMap<RangeId, Persistent>,
    ) -> Result<(Arc<Self>, BTreeMap<RangeId, Persistent>), StoreError> {
        let segment_size = options.segment_size;
        let wal = Wal::open(dir, options)?;
        let mut ranges = states.keys().map(|range| (*range, Tracked::default())).collect();
        let written = replay(&wal, &mut states, &mut ranges)?;
        let writer = Writer { wal, synced: 0, failed: false, written, segment_size, ranges };
        let node = Self { queue: StdMutex::default(), writer: StdMutex::new(writer) };
        Ok((Arc::new(node), states))
    }

    pub(crate) fn range(self: &Arc<Self>, range: RangeId) -> Result<RangeWal, StoreError> {
        let writer = lock(&self.writer);
        let tracked = writer.ranges.get(&range).ok_or(StoreError::UnknownRange { range })?;
        let rebase = tracked.rebase.clone();
        Ok(RangeWal { range, wal: self.clone(), rebase, turns: Arc::default() })
    }

    /// Queue `records`, then write and sync every queued record unless another writer synced ours.
    fn commit(&self, range: RangeId, records: &[Record]) -> Result<(), StoreError> {
        if records.is_empty() {
            return Ok(());
        }
        let encoded = records.iter().map(|record| encode(range, record));
        let encoded = encoded.collect::<Result<Vec<_>, _>>()?;
        let ticket = {
            let mut queue = lock(&self.queue);
            queue.pending.extend(encoded);
            queue.queued += records.len() as u64;
            queue.queued
        };
        let mut writer = lock(&self.writer);
        if writer.synced >= ticket {
            return Ok(());
        }
        if writer.failed {
            return Err(StoreError::Failed);
        }
        let (batch, through) = {
            let mut queue = lock(&self.queue);
            (std::mem::take(&mut queue.pending), queue.queued)
        };
        if let Err(error) = writer.write(batch) {
            writer.failed = true;
            return Err(error);
        }
        writer.synced = through;
        Ok(())
    }
}

impl Writer {
    /// Append `batch` in queue order, sync it once, then drop the segments no range needs.
    fn write(&mut self, batch: Vec<Encoded>) -> Result<(), StoreError> {
        for record in batch {
            let lsn = self.wal.append(record.kind, &record.payload)?;
            let tracked = self.ranges.get_mut(&record.range);
            let tracked = tracked.ok_or(StoreError::UnknownRange { range: record.range })?;
            let len = record_len(&record.payload);
            tracked.track(record.kind.get() == BASE_KIND, lsn.segment_id, self.written, len);
            self.written += len;
        }
        self.wal.sync()?;
        self.reclaim()
    }

    fn reclaim(&mut self) -> Result<(), StoreError> {
        let Some(oldest) = self.ranges.values().filter_map(|tracked| tracked.starts_in).min()
        else {
            return Ok(());
        };
        self.wal.remove_before(oldest)?;
        let needed = self.ranges.values().filter(|tracked| tracked.starts_in.is_some());
        let start = needed.clone().map(|tracked| tracked.starts_at).min().unwrap_or(self.written);
        let live: u64 = needed.map(|tracked| tracked.live).sum();
        let span = self.written - start;
        if span <= SPAN_PER_LIVE * live || span < MIN_SPAN_SEGMENTS * self.segment_size {
            return Ok(());
        }
        for tracked in self.ranges.values_mut() {
            if tracked.starts_in == Some(oldest) && !tracked.asked {
                tracked.asked = true;
                tracked.rebase.store(true, Ordering::Release);
            }
        }
        Ok(())
    }
}

impl Tracked {
    /// Count a record of `len` bytes at `at` in `segment`; a base restarts the range's state.
    fn track(&mut self, base: bool, segment: u64, at: u64, len: u64) {
        if base || self.starts_in.is_none() {
            self.asked &= !base;
            self.starts_in = Some(segment);
            self.starts_at = at;
            self.live = 0;
        }
        self.live += len;
    }
}

/// The bytes a record with `payload` takes in the WAL.
fn record_len(payload: &[u8]) -> u64 {
    HEADER_BYTES + payload.len() as u64
}

/// Replay each range's records from its latest base, skipping what that base replaced: a crash
/// midway through reclaiming segments can leave deltas whose earlier records are gone. Returns
/// the bytes of every record replayed or skipped.
fn replay(
    wal: &Wal,
    states: &mut BTreeMap<RangeId, Persistent>,
    ranges: &mut BTreeMap<RangeId, Tracked>,
) -> Result<u64, StoreError> {
    let mut latest_base = BTreeMap::new();
    for stored in wal.records()? {
        let stored = stored?;
        let (range, _) = split(&stored, states)?;
        if stored.record.kind.get() == BASE_KIND {
            latest_base.insert(range, stored.lsn);
        }
    }
    let mut written = 0;
    for stored in wal.records()? {
        let stored = stored?;
        let (range, body) = split(&stored, states)?;
        let len = record_len(&stored.record.payload);
        written += len;
        if latest_base.get(&range).is_some_and(|base: &Lsn| stored.lsn < *base) {
            continue;
        }
        let state = states.get_mut(&range).ok_or(StoreError::UnknownRange { range })?;
        decode(stored.record.kind.get(), body, state)?;
        let tracked = ranges.get_mut(&range).ok_or(StoreError::UnknownRange { range })?;
        tracked.track(false, stored.lsn.segment_id, written - len, len);
    }
    Ok(written)
}

/// The range a record names and the delta or base after that name.
fn split<'a>(
    stored: &'a StoredRecord,
    states: &BTreeMap<RangeId, Persistent>,
) -> Result<(RangeId, &'a [u8]), StoreError> {
    let payload = &stored.record.payload;
    let (prefix, body) = payload
        .split_first_chunk::<RANGE_PREFIX>()
        .ok_or(StoreError::ShortRecord { len: payload.len() })?;
    let range = RangeId(u64::from_le_bytes(*prefix));
    if !states.contains_key(&range) {
        return Err(StoreError::UnknownRange { range });
    }
    Ok((range, body))
}

fn decode(kind: u16, body: &[u8], state: &mut Persistent) -> Result<(), StoreError> {
    match kind {
        BASE_KIND => *state = serde_json::from_slice(body).map_err(StoreError::Decode)?,
        DELTA_KIND => {
            apply_delta(state, serde_json::from_slice(body).map_err(StoreError::Decode)?)?;
        }
        found => return Err(StoreError::UnexpectedKind { found }),
    }
    Ok(())
}

fn encode(range: RangeId, record: &Record) -> Result<Encoded, StoreError> {
    let mut payload = range.0.to_le_bytes().to_vec();
    let kind = match record {
        Record::Delta(delta) => {
            serde_json::to_writer(&mut payload, delta).map_err(StoreError::Encode)?;
            DELTA_KIND
        }
        Record::Base(base) => {
            serde_json::to_writer(&mut payload, base).map_err(StoreError::Encode)?;
            BASE_KIND
        }
    };
    Ok(Encoded { range, kind: RecordKind::new(kind)?, payload })
}

/// Write `states` as one base each into a WAL that holds nothing else yet.
pub(crate) fn write_bases(
    wal: &mut Wal,
    states: &BTreeMap<RangeId, Persistent>,
) -> Result<(), StoreError> {
    for (range, state) in states {
        let encoded = encode(*range, &Record::Base(Box::new(state.clone())))?;
        wal.append(encoded.kind, &encoded.payload)?;
    }
    wal.sync()?;
    Ok(())
}

fn lock<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(_poisoned) => std::process::abort(),
    }
}
