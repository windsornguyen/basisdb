//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Pins: reads that compaction cannot reclaim from under.

use std::collections::btree_map;
use std::ops::RangeBounds;

use crate::store::{KeyValue, Page, Store, Version, VersionError};

/// Holds the versions a read at `version` sees until it drops. Compaction
/// still raises the watermark past it, but reclaims nothing it needs.
#[derive(Debug)]
pub struct Pin<'a> {
    store: &'a Store,
    version: Version,
}

impl Store {
    /// Pin version `at`, which must be applied and not below the watermark.
    pub fn pin(&self, at: Version) -> Result<Pin<'_>, VersionError> {
        // Checked under the lock a reclaim takes to find the lowest pin, so
        // either the reclaim sees this pin or this check sees its watermark.
        let mut pins = self.lock_pins();
        self.check_readable(at)?;
        *pins.entry(at).or_default() += 1;
        Ok(Pin { store: self, version: at })
    }
}

impl Pin<'_> {
    pub fn version(&self) -> Version {
        self.version
    }

    pub(crate) fn store(&self) -> &Store {
        self.store
    }

    pub fn get(&self, key: &[u8]) -> Option<KeyValue> {
        self.store.get_at(key, self.version)
    }

    pub fn scan(&self, keys: &impl RangeBounds<Vec<u8>>, limit: usize) -> Page {
        self.store.scan_at(keys, self.version, limit)
    }

    /// The live keys in `keys`.
    pub fn count(&self, keys: &impl RangeBounds<Vec<u8>>) -> usize {
        self.store.count_at(keys, self.version)
    }
}

impl Drop for Pin<'_> {
    fn drop(&mut self) {
        let mut pins = self.store.lock_pins();
        if let btree_map::Entry::Occupied(mut held) = pins.entry(self.version) {
            *held.get_mut() -= 1;
            if *held.get() == 0 {
                held.remove();
            }
        }
    }
}
