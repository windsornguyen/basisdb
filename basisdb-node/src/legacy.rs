//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Converting the per-range Raft WALs of earlier releases into the node WAL.
//!
//! Every range's state is read from its own WAL and written as one base into a
//! new node WAL beside the data directory's other contents. Renaming that WAL
//! into place commits the conversion; only then are the per-range WALs deleted,
//! so a crash at any point leaves either them or the node WAL to open.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use basisdb_wal::{Wal, WalOptions};
use dedalus_raft::raft::Persistent;
use fs_err as fs;
use tracing::info;

use crate::config::{NodeConfig, RAFT_DIR, STALE_PREFIX};
use crate::node_wal::write_bases;
use crate::range::RangeId;
use crate::store::{StoreError, apply_delta, sync_dir};

const DELTA_KIND: u16 = 1;
const BASE_KIND: u16 = 2;
const NEXT_EXTENSION: &str = "next";
const OLD_EXTENSION: &str = "old";
const CONVERTING_EXTENSION: &str = "converting";

/// Replace the per-range WALs under `config`'s data directory with the node WAL, if any remain.
pub(crate) fn convert(
    config: &NodeConfig,
    ranges: &[RangeId],
    initial: &Persistent,
) -> Result<(), StoreError> {
    refuse_retired(config, ranges)?;
    let wal_dir = config.wal_dir();
    let converting = wal_dir.with_extension(CONVERTING_EXTENSION);
    if fs::exists(&converting)? {
        fs::remove_dir_all(&converting)?;
    }
    let legacy: Vec<_> = ranges
        .iter()
        .map(|range| (*range, config.for_range(*range).raft_dir()))
        .filter(|(_, dir)| swap_dirs(dir).iter().any(|dir| dir.exists()))
        .collect();
    if legacy.is_empty() {
        return Ok(());
    }
    if !fs::exists(&wal_dir)? {
        let mut states = BTreeMap::new();
        for (range, dir) in &legacy {
            states.insert(*range, read(dir, initial.clone())?);
        }
        write_bases(&mut Wal::open(&converting, WalOptions::default())?, &states)?;
        fs::rename(&converting, &wal_dir)?;
        sync_dir(Path::new(config.storage.data_dir.as_str()))?;
        info!(ranges = states.len(), "converted per-range Raft WALs into the node WAL");
    }
    for (range, dir) in legacy {
        for dir in swap_dirs(&dir) {
            if fs::exists(&dir)? {
                fs::remove_dir_all(&dir)?;
            }
        }
        sync_dir(Path::new(config.for_range(range).storage.data_dir.as_str()))?;
    }
    Ok(())
}

/// A retired per-range WAL has no place in the node layout, so it is refused rather than lost.
fn refuse_retired(config: &NodeConfig, ranges: &[RangeId]) -> Result<(), StoreError> {
    for range in ranges {
        let range_dir = PathBuf::from(config.for_range(*range).storage.data_dir.as_str());
        if !fs::exists(&range_dir)? {
            continue;
        }
        for entry in fs::read_dir(&range_dir)? {
            let entry = entry?;
            let retired = entry.file_name().to_string_lossy().starts_with(STALE_PREFIX);
            if retired && fs::exists(entry.path().join(RAFT_DIR))? {
                return Err(StoreError::LegacyStale { dir: entry.path() });
            }
        }
    }
    Ok(())
}

/// A per-range WAL and the directories a crash midway through swapping in its base leaves.
fn swap_dirs(dir: &Path) -> [PathBuf; 3] {
    [dir.to_path_buf(), dir.with_extension(NEXT_EXTENSION), dir.with_extension(OLD_EXTENSION)]
}

/// The state one per-range WAL holds, after settling a swap a crash interrupted.
fn read(dir: &Path, mut state: Persistent) -> Result<Persistent, StoreError> {
    finish_swap(dir)?;
    let wal = Wal::open(dir, WalOptions::default())?;
    for stored in wal.records()? {
        let stored = stored?;
        let payload = &stored.record.payload;
        match stored.record.kind.get() {
            BASE_KIND => state = serde_json::from_slice(payload).map_err(StoreError::Decode)?,
            DELTA_KIND => {
                let delta = serde_json::from_slice(payload).map_err(StoreError::Decode)?;
                apply_delta(&mut state, delta)?;
            }
            found => return Err(StoreError::UnexpectedKind { found }),
        }
    }
    Ok(state)
}

/// A base swap renamed the WAL to `.old`, then `.next` into its place, then deleted `.old`.
fn finish_swap(dir: &Path) -> Result<(), StoreError> {
    let [_, next, old] = swap_dirs(dir);
    if fs::exists(&next)? {
        if fs::exists(dir)? {
            fs::remove_dir_all(&next)?;
        } else {
            fs::rename(&next, dir)?;
        }
    }
    if fs::exists(&old)? {
        fs::remove_dir_all(&old)?;
    }
    Ok(())
}
