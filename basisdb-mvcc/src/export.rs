//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Moving a store whole, as a Raft snapshot does.
//!
//! An export holds exactly what reads at and above its floor can see, so it
//! depends only on the store's history and never on how much of that
//! history a sweep has reclaimed yet. Two replicas with one history export
//! the same versions.

use std::cmp::Reverse;
use std::ops::Bound;
use std::sync::atomic::Ordering;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::pin::Pin;
use crate::store::{Record, Store, Version, entry_bytes};

/// One version of one key. A `None` record is a delete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exported {
    pub key: Vec<u8>,
    pub version: Version,
    pub record: Option<Record>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ImportError {
    #[error("The watermark {watermark} is past the applied version {applied}.")]
    WatermarkAhead { watermark: Version, applied: Version },
    #[error("Key {} has version {version}, past the applied version {applied}.", .key.escape_ascii())]
    VersionAhead { key: Vec<u8>, version: Version, applied: Version },
}

impl Pin<'_> {
    /// Every version a read from the pin's version through `through` can
    /// see, in key order and each key's newest first: the versions above the
    /// pin, and each key's newest version at or below it when that one is
    /// live. `through` must be applied.
    pub fn export(&self, through: Version) -> impl Iterator<Item = Exported> + '_ {
        self.store().export(self.version(), through)
    }
}

impl Store {
    /// What a pin at `floor` exports. The caller holds that pin.
    pub(crate) fn export(
        &self,
        floor: Version,
        through: Version,
    ) -> impl Iterator<Item = Exported> + '_ {
        let mut anchored: Option<Vec<u8>> = None;
        self.walk((Bound::Unbounded, Bound::Unbounded)).filter_map(move |entry| {
            let (key, Reverse(version)) = entry.key();
            if *version > through {
                return None;
            }
            if *version <= floor {
                if anchored.as_ref() == Some(key) {
                    return None;
                }
                anchored = Some(key.clone());
                entry.value().as_ref()?;
            }
            Some(Exported { key: key.clone(), version: *version, record: entry.value().clone() })
        })
    }

    /// Rebuild a store from an export taken with its floor at `watermark`
    /// and through `applied`.
    pub fn import(
        watermark: Version,
        applied: Version,
        versions: impl IntoIterator<Item = Exported>,
    ) -> Result<Store, ImportError> {
        if watermark > applied {
            return Err(ImportError::WatermarkAhead { watermark, applied });
        }
        let store = Store::new();
        for Exported { key, version, record } in versions {
            if version > applied {
                return Err(ImportError::VersionAhead { key, version, applied });
            }
            store.bytes.fetch_add(entry_bytes(&key, record.as_ref()), Ordering::Relaxed);
            store.entries.insert((key, Reverse(version)), record);
        }
        store.applied.store(applied, Ordering::Release);
        store.watermark.store(watermark, Ordering::Release);
        // An export already left out everything a sweep below the floor removes.
        store.reclaimed.store(watermark, Ordering::Relaxed);
        Ok(store)
    }
}
