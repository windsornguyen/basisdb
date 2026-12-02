//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Pins: reads that compaction cannot reclaim from under.

use std::collections::btree_map;
use std::ops::RangeBounds;
use std::sync::Arc;

use crate::export::Exported;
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
        self.add_pin(at)?;
        Ok(Pin { store: self, version: at })
    }

    /// Pin version `at` through a handle to the store, so the pin can move
    /// to another thread while the applier goes on.
    pub fn pin_shared(self: &Arc<Self>, at: Version) -> Result<SharedPin, VersionError> {
        self.add_pin(at)?;
        Ok(SharedPin { store: self.clone(), version: at })
    }

    fn add_pin(&self, at: Version) -> Result<(), VersionError> {
        // Checked under the lock a reclaim takes to find the lowest pin, so
        // either the reclaim sees this pin or this check sees its watermark.
        let mut pins = self.lock_pins();
        self.check_readable(at)?;
        *pins.entry(at).or_default() += 1;
        Ok(())
    }

    fn drop_pin(&self, at: Version) {
        let mut pins = self.lock_pins();
        if let btree_map::Entry::Occupied(mut held) = pins.entry(at) {
            *held.get_mut() -= 1;
            if *held.get() == 0 {
                held.remove();
            }
        }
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
        self.store.drop_pin(self.version);
    }
}

/// A pin that holds its store alive.
#[derive(Debug)]
pub struct SharedPin {
    store: Arc<Store>,
    version: Version,
}

impl SharedPin {
    pub fn version(&self) -> Version {
        self.version
    }

    pub fn get(&self, key: &[u8]) -> Option<KeyValue> {
        self.store.get_at(key, self.version)
    }

    pub fn scan(&self, keys: &impl RangeBounds<Vec<u8>>, limit: usize) -> Page {
        self.store.scan_at(keys, self.version, limit)
    }

    /// What `Pin::export` returns for a pin at the same version.
    pub fn export(&self, through: Version) -> impl Iterator<Item = Exported> + '_ {
        self.store.export(self.version, through)
    }
}

impl Drop for SharedPin {
    fn drop(&mut self) {
        self.store.drop_pin(self.version);
    }
}
