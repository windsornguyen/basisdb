//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Reclaiming versions below the watermark a bounded batch at a time, so no one `apply` or
//! `compact` walks the whole keyspace while the entries behind it wait.

use std::cmp::Reverse;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering, fence};

use crate::store::{Entry, Store, Version, entry_bytes};

/// Entries one `apply` or `compact` visits at most, rounded up to the end of a key.
const SWEEP_BUDGET: usize = 512;

/// A pass over the keyspace that removes every version no read at or above `below` can see.
#[derive(Debug)]
pub(crate) struct Sweep {
    below: Version,
    /// The last key the pass finished, so it resumes after it.
    after: Option<Vec<u8>>,
}

impl Store {
    /// Advance the sweep by one batch, starting a pass when the watermark and the pins allow
    /// more to go. A pass keeps its target to the end, and `reclaimed` rises only when it ends.
    pub(crate) fn reclaim(&self) {
        let pending = self.lock_sweep().take();
        let mut sweep = if let Some(sweep) = pending {
            sweep
        } else {
            let watermark = self.watermark.load(Ordering::Relaxed);
            let target = self.lowest_pin().map_or(watermark, |pin| pin.min(watermark));
            if target <= self.reclaimed.load(Ordering::Relaxed) {
                return;
            }
            Sweep { below: target, after: None }
        };
        if self.sweep_batch(&mut sweep) {
            self.reclaimed.store(sweep.below, Ordering::Relaxed);
        } else {
            *self.lock_sweep() = Some(sweep);
        }
    }

    /// Sweep whole keys from where `sweep` stopped until the budget is spent. Each key keeps
    /// its newest version at or below the target, its anchor, when that version is live. A
    /// tombstone anchor reads the same as no entry, so it goes too. Returns whether the pass
    /// reached the end of the keyspace.
    fn sweep_batch(&self, sweep: &mut Sweep) -> bool {
        // Pairs with the fence in `recheck`: a reader that observes any removal below also
        // observes the watermark that allowed it.
        fence(Ordering::Release);
        let start = sweep
            .after
            .take()
            .map_or(Bound::Unbounded, |key| Bound::Excluded((key, Reverse(Version::MIN))));
        let mut anchored: Option<Entry<'_>> = None;
        let mut doomed: Vec<Entry<'_>> = Vec::new();
        let mut last_key: Option<Vec<u8>> = None;
        for (visited, entry) in self.entries.range((start, Bound::Unbounded)).enumerate() {
            let (key, Reverse(version)) = entry.key();
            if last_key.as_ref() != Some(key) {
                if visited >= SWEEP_BUDGET {
                    remove_oldest_first(&self.bytes, &mut doomed);
                    sweep.after = last_key;
                    return false;
                }
                last_key = Some(key.clone());
            }
            if *version > sweep.below {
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
        true
    }

    fn lock_sweep(&self) -> std::sync::MutexGuard<'_, Option<Sweep>> {
        // Only the applier locks it, and only to swap the pass in and out.
        self.sweep.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Older versions go first, so a concurrent reader of the key never finds an older version
/// where its anchor was.
fn remove_oldest_first(bytes: &AtomicU64, doomed: &mut Vec<Entry<'_>>) {
    while let Some(entry) = doomed.pop() {
        bytes.fetch_sub(entry_bytes(&entry.key().0, entry.value().as_ref()), Ordering::Relaxed);
        entry.remove();
    }
}
