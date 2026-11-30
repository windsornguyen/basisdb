//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The memtable: versions applied since the last flush, in stored-key order.

use std::ops::Bound;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_skiplist::SkipMap;

use crate::Revision;
use crate::error::Corruption;
use crate::fragments::Fragments;
use crate::key;
use crate::span::Span;

/// A stored key and its encoded value.
pub(crate) type Entry = (Vec<u8>, Vec<u8>);

/// Two vector headers and a skiplist node with its tower, per entry.
const ENTRY_OVERHEAD: usize = 2 * size_of::<Vec<u8>>() + 48;

/// One applier inserts while any number of readers read. A reader at `s`
/// ignores every version above `s`, so it never sees a partial transaction
/// below the published revision.
#[derive(Debug, Default)]
pub(crate) struct Memtable {
    entries: SkipMap<Vec<u8>, Vec<u8>>,
    tombstones: RwLock<Fragments>,
    bytes: AtomicU64,
}

impl Memtable {
    pub(crate) fn insert(&self, stored: Vec<u8>, value: Vec<u8>) {
        let bytes = stored.len() + value.len() + ENTRY_OVERHEAD;
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.entries.insert(stored, value);
    }

    pub(crate) fn insert_range(&self, span: Span, revision: Revision) {
        let bytes = span.start.len() + span.end.as_ref().map_or(0, Vec::len) + 8;
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.write_tombstones().insert(span, revision);
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Bytes held, entry overhead and range tombstones included.
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn copy_tombstones(&self) -> Fragments {
        self.read_tombstones().clone()
    }

    pub(crate) fn cover(&self, user_key: &[u8], at: Revision) -> Revision {
        self.read_tombstones().cover(user_key, at)
    }

    /// The stored versions of `user_key` at or below `at`, newest first.
    pub(crate) fn read_versions(&self, user_key: &[u8], at: Revision) -> Vec<Entry> {
        let prefix = key::escape(user_key);
        let seek = key::seek(user_key, at);
        let mut out = Vec::new();
        let mut entry = self.entries.lower_bound(Bound::Included(&seek));
        while let Some(found) = entry {
            // Escaped keys are prefix-free, so the prefix names exactly one key.
            if !found.key().starts_with(&prefix) {
                break;
            }
            out.push((found.key().clone(), found.value().clone()));
            entry = found.next();
        }
        out
    }

    /// The first entry at or after `from` and before `end`.
    pub(crate) fn next(&self, from: Bound<&Vec<u8>>, end: Option<&Vec<u8>>) -> Option<Entry> {
        let entry = self.entries.lower_bound(from)?;
        if end.is_some_and(|end| entry.key() >= end) {
            return None;
        }
        Some((entry.key().clone(), entry.value().clone()))
    }

    /// Insert every entry and range tombstone of this memtable into `target`.
    pub(crate) fn copy_into(&self, target: &Memtable) {
        for entry in &self.entries {
            target.insert(entry.key().clone(), entry.value().clone());
        }
        for (span, revision) in self.read_tombstones().list() {
            target.insert_range(span, revision);
        }
    }

    /// A memtable holding the versions and tombstones above `through`.
    pub(crate) fn split_above(&self, through: Revision) -> Result<Memtable, Corruption> {
        let rest = Memtable::default();
        for entry in &self.entries {
            if key::decode(entry.key())?.revision > through {
                rest.insert(entry.key().clone(), entry.value().clone());
            }
        }
        for (span, revision) in self.read_tombstones().list() {
            if revision > through {
                rest.insert_range(span, revision);
            }
        }
        Ok(rest)
    }

    fn read_tombstones(&self) -> std::sync::RwLockReadGuard<'_, Fragments> {
        // A panic cannot leave the fragments half-built: `insert` replaces them whole.
        self.tombstones.read().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_tombstones(&self) -> std::sync::RwLockWriteGuard<'_, Fragments> {
        self.tombstones.write().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
