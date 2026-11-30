//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A multi-version store read at snapshots (`spec/01-mvcc.md`).
//!
//! Every version of every key lives in one ordered keyspace,
//! `(key, Reverse(version)) -> Option<Record>`, so a key's versions sort
//! newest first and `None` is a tombstone. One applier writes it; readers at
//! any applied version run concurrently and never block the applier.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::{Bound, RangeBounds, RangeInclusive};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering, fence};

use crossbeam_skiplist::SkipMap;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::txn::{self, Compare, Conflict, Op, Response, Txn, TxnOutcome};
use crate::value::Value;

/// On one Raft range this is the applying log index; interval-time timestamps
/// come later.
pub type Version = u64;

pub(crate) type Versioned = (Vec<u8>, Reverse<Version>);
pub(crate) type VersionedRange = (Bound<Versioned>, Bound<Versioned>);
pub(crate) type Entry<'a> = crossbeam_skiplist::map::Entry<'a, Versioned, Option<Record>>;

/// A key's value and etcd's per-key metadata. The entry's own version is its
/// mod revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub value: Value,
    /// The version of the put that created the key since its last delete.
    pub create_revision: Version,
    /// Puts since creation: 1 for the creating put.
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyValue {
    pub key: Vec<u8>,
    pub mod_revision: Version,
    pub record: Record,
}

/// Live keys in key order, and whether the limit cut off more.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    pub kvs: Vec<KeyValue>,
    pub more: bool,
}

/// One put, or a delete when `record` is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub key: Vec<u8>,
    pub revision: Version,
    pub record: Option<Record>,
}

/// Whether `apply` returns the events it wrote. A caller with no reader for
/// them skips the copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Events {
    Collect,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum VersionError {
    #[error("Version {requested} is compacted. The compaction watermark is {watermark}.")]
    Compacted { requested: Version, watermark: Version },
    #[error("Version {requested} is not applied yet. The last applied version is {applied}.")]
    Future { requested: Version, applied: Version },
}

/// `apply` and `compact` have one caller, the applier. Reads and pins may
/// come from any thread at once.
#[derive(Debug, Default)]
pub struct Store {
    pub(crate) entries: SkipMap<Versioned, Option<Record>>,
    /// Published with Release after a transaction's last write, so a reader
    /// at or below it sees whole transactions.
    pub(crate) applied: AtomicU64,
    /// Reads below it, and events at or below it, are refused.
    pub(crate) watermark: AtomicU64,
    /// Versions below it are physically gone. It trails the watermark
    /// while pins hold it back. Only the applier touches it.
    pub(crate) reclaimed: AtomicU64,
    /// Key and value bytes of every version held, tombstones and versions
    /// awaiting reclaim included, because all of them occupy memory.
    pub(crate) bytes: AtomicU64,
    /// Pinned versions and how many pins hold each.
    pub(crate) pins: Mutex<BTreeMap<Version, usize>>,
    #[cfg(debug_assertions)]
    applying: std::sync::atomic::AtomicBool,
}

impl Store {
    pub fn new() -> Self {
        Store::default()
    }

    pub fn applied(&self) -> Version {
        self.applied.load(Ordering::Acquire)
    }

    pub fn watermark(&self) -> Version {
        self.watermark.load(Ordering::Acquire)
    }

    /// Key and value bytes of every version the store holds.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Evaluate the compares against the state at the last applied version,
    /// then run the chosen branch at `version`. Every refusal happens before
    /// the first write, so a refused transaction changes nothing.
    pub fn apply(
        &self,
        version: Version,
        txn: Txn,
        events: Events,
    ) -> Result<TxnOutcome, Conflict> {
        #[cfg(debug_assertions)]
        let _applier = Applier::enter(&self.applying);
        let last = self.applied.load(Ordering::Relaxed);
        if version <= last {
            return Err(Conflict::VersionNotIncreasing { version, last });
        }
        txn::check_writes(&txn.success)?;
        txn::check_writes(&txn.failure)?;
        let succeeded = txn.compares.iter().all(|compare| self.holds(compare, last));
        let ops = if succeeded { txn.success } else { txn.failure };
        self.check_atomic(&ops, last)?;
        // Readers stop at the published version, so writes at `version` stay
        // invisible until the store below publishes it.
        let mut events = match events {
            Events::Collect => Some(Vec::new()),
            Events::Skip => None,
        };
        let responses = ops.into_iter().map(|op| self.execute(op, version, &mut events)).collect();
        let mut events = events.unwrap_or_default();
        // Stable, so the keys one op writes keep their order.
        events.sort_by(|a, b| a.key.cmp(&b.key));
        self.applied.store(version, Ordering::Release);
        self.reclaim();
        Ok(TxnOutcome { succeeded, responses, events })
    }

    /// An atomic mutation reads bytes. A branch writes each key once, so the
    /// state at `at` is the value every mutation in the branch will read.
    fn check_atomic(&self, ops: &[Op], at: Version) -> Result<(), Conflict> {
        for op in ops {
            let Op::Atomic { key, .. } = op else { continue };
            let current = self.find(&(key.clone(), Reverse(at)));
            let record = current.as_ref().and_then(|entry| entry.value().as_ref());
            if record.is_some_and(|record| !matches!(record.value, Value::Bytes(_))) {
                return Err(Conflict::NotBytes { key: key.clone() });
            }
        }
        Ok(())
    }

    fn holds(&self, compare: &Compare, at: Version) -> bool {
        let mut matched = false;
        for entry in self.newest(versioned(&compare.keys), at) {
            let Some(record) = entry.value() else { continue };
            matched = true;
            if !compare.holds(Some((entry.key().1.0, record))) {
                return false;
            }
        }
        matched || compare.holds(None)
    }

    fn execute(&self, op: Op, version: Version, events: &mut Option<Vec<Event>>) -> Response {
        match op {
            Op::Put { key, value } => {
                self.write(key, value, version, events);
                Response::Put
            }
            Op::Atomic { key, mutation, param } => {
                let previous = self.find(&(key.clone(), Reverse(version)));
                let current = match previous.as_ref().and_then(|entry| entry.value().as_ref()) {
                    Some(Record { value: Value::Bytes(bytes), .. }) => Some(bytes.as_slice()),
                    _ => None,
                };
                let value = Value::Bytes(mutation.apply(current, &param));
                self.write(key, value, version, events);
                Response::Atomic
            }
            Op::DeleteRange { keys } => {
                let live: Vec<Vec<u8>> = self
                    .newest(versioned(&keys), version)
                    .filter(|entry| entry.value().is_some())
                    .map(|entry| entry.key().0.clone())
                    .collect();
                for key in &live {
                    self.hold(key, None);
                    self.entries.insert((key.clone(), Reverse(version)), None);
                    if let Some(events) = events {
                        events.push(Event { key: key.clone(), revision: version, record: None });
                    }
                }
                Response::DeleteRange { deleted: live.len() as u64 }
            }
            Op::Range { keys, limit } => Response::Range(self.scan_at(&keys, version, limit)),
        }
    }

    fn write(&self, key: Vec<u8>, value: Value, version: Version, events: &mut Option<Vec<Event>>) {
        // The write's own entry is the probe: no version of the key sits at `version` yet.
        let probe = (key, Reverse(version));
        let previous = self.find(&probe);
        let record = match previous.as_ref().and_then(|entry| entry.value().as_ref()) {
            Some(old) => {
                Record { value, create_revision: old.create_revision, version: old.version + 1 }
            }
            None => Record { value, create_revision: version, version: 1 },
        };
        self.hold(&probe.0, Some(&record));
        if let Some(events) = events {
            let record = Some(record.clone());
            events.push(Event { key: probe.0.clone(), revision: version, record });
        }
        self.entries.insert(probe, Some(record));
    }

    fn hold(&self, key: &[u8], record: Option<&Record>) {
        self.bytes.fetch_add(entry_bytes(key, record), Ordering::Relaxed);
    }

    /// Raise the watermark to `below`. Versions no read at or above it can
    /// see are reclaimed now, or by a later `apply` or `compact` once the
    /// pins below it are dropped.
    pub fn compact(&self, below: Version) -> Result<(), VersionError> {
        #[cfg(debug_assertions)]
        let _applier = Applier::enter(&self.applying);
        let applied = self.applied.load(Ordering::Relaxed);
        if below > applied {
            return Err(VersionError::Future { requested: below, applied });
        }
        let watermark = self.watermark.load(Ordering::Relaxed);
        if below < watermark {
            return Err(VersionError::Compacted { requested: below, watermark });
        }
        self.watermark.store(below, Ordering::Release);
        self.reclaim();
        Ok(())
    }

    fn reclaim(&self) {
        let watermark = self.watermark.load(Ordering::Relaxed);
        let reclaimed = self.reclaimed.load(Ordering::Relaxed);
        if reclaimed == watermark {
            return;
        }
        let target = self.lowest_pin().map_or(watermark, |pin| pin.min(watermark));
        if target > reclaimed {
            self.sweep(target);
            self.reclaimed.store(target, Ordering::Relaxed);
        }
    }

    /// Remove every version no read at or above `below` can see. Each key
    /// keeps its newest version at or below `below`, its anchor, when that
    /// version is live. A tombstone anchor reads the same as no entry, so it
    /// goes too.
    fn sweep(&self, below: Version) {
        // Pairs with the fence in `recheck`: a reader that observes any
        // removal below also observes the watermark that allowed it.
        fence(Ordering::Release);
        let mut anchored: Option<Entry<'_>> = None;
        let mut doomed: Vec<Entry<'_>> = Vec::new();
        for entry in &self.entries {
            let (key, Reverse(version)) = entry.key();
            if *version > below {
                continue;
            }
            if anchored.as_ref().is_none_or(|anchor| anchor.key().0 != *key) {
                remove_oldest_first(&self.bytes, &mut doomed);
                anchored = Some(entry.clone());
                if entry.value().is_some() {
                    continue;
                }
            }
            doomed.push(entry);
        }
        remove_oldest_first(&self.bytes, &mut doomed);
    }

    /// The newest value of `key` at or before version `at`.
    pub fn get(&self, key: &[u8], at: Version) -> Result<Option<KeyValue>, VersionError> {
        self.check_readable(at)?;
        let found = self.get_at(key, at);
        self.recheck(at)?;
        Ok(found)
    }

    /// The live keys in `keys` at version `at`, in key order, at most
    /// `limit` of them.
    pub fn scan(
        &self,
        keys: &impl RangeBounds<Vec<u8>>,
        at: Version,
        limit: usize,
    ) -> Result<Page, VersionError> {
        self.check_readable(at)?;
        let page = self.scan_at(keys, at, limit);
        self.recheck(at)?;
        Ok(page)
    }

    /// Every put and delete in `keys` at the applied versions in
    /// `versions`, in version order and then key order. Compaction may drop
    /// events at or below the watermark, so the first version must exceed it.
    pub fn events(
        &self,
        keys: &impl RangeBounds<Vec<u8>>,
        versions: RangeInclusive<Version>,
    ) -> Result<Vec<Event>, VersionError> {
        let (start, end) = versions.into_inner();
        let through = self.applied.load(Ordering::Acquire).min(end);
        let watermark = self.watermark.load(Ordering::Acquire);
        if start <= watermark {
            return Err(VersionError::Compacted { requested: start, watermark });
        }
        let mut events: Vec<Event> = self
            .walk(versioned(keys))
            .filter(|entry| (start..=through).contains(&entry.key().1.0))
            .map(|entry| Event {
                key: entry.key().0.clone(),
                revision: entry.key().1.0,
                record: entry.value().clone(),
            })
            .collect();
        fence(Ordering::Acquire);
        let watermark = self.watermark.load(Ordering::Relaxed);
        if start <= watermark {
            return Err(VersionError::Compacted { requested: start, watermark });
        }
        // Stable, so events of one version stay in key order.
        events.sort_by_key(|event| event.revision);
        Ok(events)
    }

    pub(crate) fn check_readable(&self, at: Version) -> Result<(), VersionError> {
        let applied = self.applied.load(Ordering::Acquire);
        if at > applied {
            return Err(VersionError::Future { requested: at, applied });
        }
        check_watermark(at, self.watermark.load(Ordering::Acquire))
    }

    /// A sweep may have passed `at` while the read ran, and then the read
    /// may have missed versions it needed.
    fn recheck(&self, at: Version) -> Result<(), VersionError> {
        fence(Ordering::Acquire);
        check_watermark(at, self.watermark.load(Ordering::Relaxed))
    }

    fn lowest_pin(&self) -> Option<Version> {
        self.lock_pins().keys().next().copied()
    }

    pub(crate) fn lock_pins(&self) -> std::sync::MutexGuard<'_, BTreeMap<Version, usize>> {
        // A panic cannot leave the map half-edited, so a poisoned lock holds
        // a whole map.
        self.pins.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The entry of the newest version of the probe's key at or before the
    /// probe's version, live or a tombstone.
    fn find(&self, probe: &Versioned) -> Option<Entry<'_>> {
        let entry = self.entries.lower_bound(Bound::Included(probe))?;
        (entry.key().0 == probe.0).then_some(entry)
    }

    pub(crate) fn get_at(&self, key: &[u8], at: Version) -> Option<KeyValue> {
        let probe = (key.to_vec(), Reverse(at));
        let entry = self.find(&probe)?;
        let record = entry.value().as_ref()?.clone();
        Some(KeyValue { key: probe.0, mod_revision: entry.key().1.0, record })
    }

    /// The live keys in `keys` at version `at`.
    pub(crate) fn count_at(&self, keys: &impl RangeBounds<Vec<u8>>, at: Version) -> usize {
        self.newest(versioned(keys), at).filter(|entry| entry.value().is_some()).count()
    }

    pub(crate) fn scan_at(
        &self,
        keys: &impl RangeBounds<Vec<u8>>,
        at: Version,
        limit: usize,
    ) -> Page {
        let mut kvs = Vec::new();
        for entry in self.newest(versioned(keys), at) {
            let Some(kv) = key_value(&entry) else { continue };
            if kvs.len() == limit {
                return Page { kvs, more: true };
            }
            kvs.push(kv);
        }
        Page { kvs, more: false }
    }

    /// The entries in `range`, in order. It steps with `Entry::next`
    /// because the iterator of `SkipMap::range` in crossbeam-skiplist 0.1.3
    /// never releases the nodes it passes, so they would outlive compaction
    /// (crossbeam-rs/crossbeam#1178).
    pub(crate) fn walk(&self, range: VersionedRange) -> impl Iterator<Item = Entry<'_>> {
        let (start, end) = range;
        let first = self.entries.lower_bound(start.as_ref());
        std::iter::successors(first, Entry::next)
            .take_while(move |entry| (Bound::Unbounded, end.as_ref()).contains(entry.key()))
    }

    /// The newest entry at or before `at` of each key in `range`, live or a
    /// tombstone, in key order.
    fn newest(&self, range: VersionedRange, at: Version) -> impl Iterator<Item = Entry<'_>> {
        let mut resolved: Option<Entry<'_>> = None;
        self.walk(range).filter(move |entry| {
            let (key, Reverse(version)) = entry.key();
            if *version > at || resolved.as_ref().is_some_and(|last| last.key().0 == *key) {
                return false;
            }
            resolved = Some(entry.clone());
            true
        })
    }
}

fn check_watermark(at: Version, watermark: Version) -> Result<(), VersionError> {
    if at < watermark {
        return Err(VersionError::Compacted { requested: at, watermark });
    }
    Ok(())
}

fn key_value(entry: &Entry<'_>) -> Option<KeyValue> {
    let record = entry.value().as_ref()?;
    let (key, Reverse(version)) = entry.key();
    Some(KeyValue { key: key.clone(), mod_revision: *version, record: record.clone() })
}

pub(crate) fn entry_bytes(key: &[u8], record: Option<&Record>) -> u64 {
    let value = record.map_or(0, |record| record.value.payload_bytes());
    (key.len() + value) as u64
}

/// Older versions go first, so a concurrent reader of the key never finds
/// an older version where its anchor was.
fn remove_oldest_first(bytes: &AtomicU64, doomed: &mut Vec<Entry<'_>>) {
    while let Some(entry) = doomed.pop() {
        bytes.fetch_sub(entry_bytes(&entry.key().0, entry.value().as_ref()), Ordering::Relaxed);
        entry.remove();
    }
}

/// A key's versions sort newest first: its first entry has version MAX and
/// its last version MIN.
fn versioned(keys: &impl RangeBounds<Vec<u8>>) -> VersionedRange {
    let start = match keys.start_bound() {
        Bound::Included(key) => Bound::Included((key.clone(), Reverse(Version::MAX))),
        Bound::Excluded(key) => Bound::Excluded((key.clone(), Reverse(Version::MIN))),
        Bound::Unbounded => Bound::Unbounded,
    };
    let end = match keys.end_bound() {
        Bound::Included(key) => Bound::Included((key.clone(), Reverse(Version::MIN))),
        Bound::Excluded(key) => Bound::Excluded((key.clone(), Reverse(Version::MAX))),
        Bound::Unbounded => Bound::Unbounded,
    };
    (start, end)
}

/// Asserts that `apply` and `compact` never run at once.
#[cfg(debug_assertions)]
struct Applier<'a>(&'a std::sync::atomic::AtomicBool);

#[cfg(debug_assertions)]
impl<'a> Applier<'a> {
    fn enter(flag: &'a std::sync::atomic::AtomicBool) -> Self {
        let busy = flag.swap(true, Ordering::Acquire);
        assert!(!busy, "Two threads wrote one Store at once, but it allows one applier.");
        Applier(flag)
    }
}

#[cfg(debug_assertions)]
impl Drop for Applier<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
