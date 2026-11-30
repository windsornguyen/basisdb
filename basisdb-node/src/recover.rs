//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! `bdb recover --force-new-cluster`: restart a cluster that lost its quorum
//! from one stopped node's most advanced Raft state.
//!
//! As etcd's `--force-new-cluster` does, the log is kept and only the
//! membership is replaced. The new membership is one more log entry, a
//! configuration naming only this node at a new incarnation, which takes
//! effect on append (§4.1) and commits once the node elects itself.
//! Rewriting `bootstrap_config` instead would do nothing, because any
//! configuration entry in the log overrides it, and truncating the log to
//! remove those entries would discard entries a quorum may have acknowledged.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use basisdb_wal::{Wal, WalOptions};
use dedalus_raft::raft::{Entry, EntryPayload, Persistent};
use dedalus_raft::{Configuration, LogIndex, Term};
use fs_err as fs;
use thiserror::Error;
use tracing::{info, warn};

use crate::config::{NodeConfig, RANGES_DIR, SNAPSHOT_DIR, STALE_PREFIX, WAL_DIR};
use crate::incarnation::{
    Durability, IncarnationError, MemberId, Reservation, Slot, configuration, digest, newest_member,
};
use crate::legacy;
use crate::node_wal::{NodeWal, write_bases};
use crate::range::{RangeId, spans};
use crate::runtime::{RuntimeError, restore_snapshot};
use crate::snapshot::{SnapshotError, current_path, read_meta};
use crate::store::{StoreError, sync_dir};

#[derive(Debug, Error)]
pub(crate) enum RecoverError {
    #[error("{data_dir} holds no Raft state to recover for range {range}")]
    NoState { data_dir: PathBuf, range: RangeId },
    #[error("reading the Raft state in {dir} failed")]
    Store {
        dir: PathBuf,
        #[source]
        source: StoreError,
    },
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Incarnation(#[from] IncarnationError),
    #[error("moving {from} to {to} failed")]
    Move {
        from: PathBuf,
        to: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// The state a recover kept, and the member that now serves it alone.
#[derive(Debug, Clone)]
pub struct Recovered {
    /// The only voter of the new configuration.
    pub member: MemberId,
    /// The directory whose Raft state was kept: the data directory or a stale one in it.
    pub from: PathBuf,
    /// The last log entry of that state; acknowledged writes after it may be lost.
    pub last_index: LogIndex,
    /// The term of that entry.
    pub last_term: Term,
}

/// Raft state found in one directory, beside its snapshot.
struct Candidate {
    home: PathBuf,
    persistent: Persistent,
}

impl Candidate {
    fn position(&self) -> (Term, LogIndex) {
        (self.persistent.log.last_term(), self.persistent.log.last_index())
    }
}

/// In each range of the stopped node, make the most advanced Raft state a
/// one-voter cluster of this node, all at one new incarnation, and vouch for
/// every range at once so the next boot resumes them together.
pub async fn force_new_cluster(config: &NodeConfig) -> anyhow::Result<Vec<Recovered>> {
    let ranges: Vec<RangeId> = spans(&config.split_keys)?.into_iter().map(|(id, _)| id).collect();
    legacy::convert(config, &ranges, &Persistent::default()).map_err(RuntimeError::from)?;
    let data_dir = PathBuf::from(config.storage.data_dir.as_str());
    let chosen = most_advanced(&data_dir, &ranges)?;
    let reservation = match &config.durability {
        Durability::Stable => None,
        Durability::Rollback(rollback) => Some(rollback.counter.reserve(config.slot).await?),
    };
    let member = if let Some(Reservation { member, .. }) = &reservation {
        *member
    } else {
        local_member(config.slot, &chosen)?
    };
    if chosen.values().any(|candidate| candidate.home != data_dir) {
        make_live(config, &chosen, member)?;
    }
    let states: BTreeMap<RangeId, Persistent> = chosen
        .iter()
        .map(|(range, candidate)| (*range, alone(candidate.persistent.clone(), member)))
        .collect();
    let wal_dir = config.wal_dir();
    let written = Wal::open(&wal_dir, WalOptions::default())
        .map_err(StoreError::from)
        .and_then(|mut wal| write_bases(&mut wal, &states));
    written.map_err(|source| RecoverError::Store { dir: wal_dir, source })?;
    let mut recovered = Vec::with_capacity(chosen.len());
    for candidate in chosen.into_values() {
        let (last_term, last_index) = candidate.position();
        warn!(%member, last_index, last_term, from = %candidate.home.display(), "forced a new cluster");
        recovered.push(Recovered { member, from: candidate.home, last_index, last_term });
    }
    if let (Some(reservation), Durability::Rollback(rollback)) = (reservation, &config.durability) {
        let states: Vec<Persistent> = states.into_values().collect();
        rollback.counter.vouch(reservation, &digest(&states)?).await?;
    }
    Ok(recovered)
}

/// On a stable disk, the next member of the slot after the newest any range names.
fn local_member(
    slot: Slot,
    chosen: &BTreeMap<RangeId, Candidate>,
) -> Result<MemberId, RecoverError> {
    let mut newest = MemberId::first(slot);
    for candidate in chosen.values() {
        let member = next_local_member(slot, &candidate.persistent)?;
        if member.incarnation() > newest.incarnation() {
            newest = member;
        }
    }
    Ok(newest)
}

/// For each range, the live state or a retired one, whichever is furthest by (last log term, last
/// log index); a tie keeps the live one.
fn most_advanced(
    data_dir: &Path,
    ranges: &[RangeId],
) -> Result<BTreeMap<RangeId, Candidate>, RecoverError> {
    let mut best: BTreeMap<RangeId, Candidate> = BTreeMap::new();
    for home in homes(data_dir)? {
        for (range, persistent) in load(&home, ranges)? {
            let candidate = Candidate { home: home.clone(), persistent };
            info!(dir = %home.display(), %range, position = ?candidate.position(), "found Raft state");
            if best.get(&range).is_none_or(|best| candidate.position() > best.position()) {
                best.insert(range, candidate);
            }
        }
    }
    for range in ranges {
        if best.get(range).is_none_or(|best| best.position() <= (0, 0)) {
            return Err(RecoverError::NoState { data_dir: data_dir.to_path_buf(), range: *range });
        }
    }
    Ok(best)
}

/// The data directory, then each stale directory in it, in name order.
fn homes(data_dir: &Path) -> Result<Vec<PathBuf>, RecoverError> {
    let listing = |source: io::Error| RecoverError::Store {
        dir: data_dir.to_path_buf(),
        source: source.into(),
    };
    let mut stale = Vec::new();
    for entry in fs::read_dir(data_dir).map_err(listing)? {
        let entry = entry.map_err(listing)?;
        if entry.file_name().to_string_lossy().starts_with(STALE_PREFIX) {
            stale.push(entry.path());
        }
    }
    stale.sort();
    Ok([data_dir.to_path_buf()].into_iter().chain(stale).collect())
}

/// Every range's Raft state in `home`, each brought up to its snapshot as a boot would.
fn load(home: &Path, ranges: &[RangeId]) -> Result<BTreeMap<RangeId, Persistent>, RecoverError> {
    let wal_dir = home.join(WAL_DIR);
    if !wal_dir.exists() {
        return Ok(BTreeMap::new());
    }
    let initial = ranges.iter().map(|range| (*range, Persistent::default())).collect();
    let (wal, mut states) = NodeWal::open(&wal_dir, WalOptions::default(), initial)
        .map_err(|source| RecoverError::Store { dir: wal_dir.clone(), source })?;
    drop(wal);
    for (range, persistent) in &mut states {
        let snapshot = current_path(&range_home(home, *range).join(SNAPSHOT_DIR));
        if snapshot.exists() {
            restore_snapshot(persistent, read_meta(&snapshot)?)?;
        }
    }
    Ok(states)
}

/// A range's directory under `home`, which a stale directory lays out as the data directory does.
fn range_home(home: &Path, range: RangeId) -> PathBuf {
    home.join(RANGES_DIR).join(range.to_string())
}

/// On a stable disk, the member after the newest incarnation of this slot the state names.
fn next_local_member(slot: Slot, persistent: &Persistent) -> Result<MemberId, IncarnationError> {
    let newest = newest_member(slot, &configuration(persistent)).unwrap_or(MemberId::first(slot));
    let incarnation =
        newest.incarnation().checked_add(1).ok_or(IncarnationError::Exhausted { slot })?;
    Ok(MemberId::new(slot, incarnation))
}

/// Keep the live WAL and every snapshot a retired state replaces as `stale-recover-<incarnation>`,
/// and move each chosen retired snapshot into its range.
fn make_live(
    config: &NodeConfig,
    chosen: &BTreeMap<RangeId, Candidate>,
    member: MemberId,
) -> Result<(), RecoverError> {
    let data_dir = PathBuf::from(config.storage.data_dir.as_str());
    let aside = data_dir.join(format!("{STALE_PREFIX}recover-{}", member.incarnation()));
    create_dir_all(&aside)?;
    moved(&config.wal_dir(), &aside.join(WAL_DIR))?;
    for (range, candidate) in chosen.iter().filter(|(_, candidate)| candidate.home != data_dir) {
        let (live, kept) = (range_home(&data_dir, *range), range_home(&aside, *range));
        let retired = range_home(&candidate.home, *range);
        create_dir_all(&kept)?;
        moved(&live.join(SNAPSHOT_DIR), &kept.join(SNAPSHOT_DIR))?;
        create_dir_all(&live)?;
        moved(&retired.join(SNAPSHOT_DIR), &live.join(SNAPSHOT_DIR))?;
        for dir in [&kept, &live, &retired].into_iter().filter(|dir| dir.exists()) {
            synced(dir)?;
        }
    }
    if aside.join(RANGES_DIR).exists() {
        synced(&aside.join(RANGES_DIR))?;
    }
    synced(&aside)?;
    synced(&data_dir)
}

/// Rename `from` to `to` when `from` exists.
fn moved(from: &Path, to: &Path) -> Result<(), RecoverError> {
    if !from.exists() {
        return Ok(());
    }
    fs::rename(from, to).map_err(|source| RecoverError::Move {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        source,
    })
}

fn create_dir_all(dir: &Path) -> Result<(), RecoverError> {
    fs::create_dir_all(dir).map_err(|source| RecoverError::Move {
        from: dir.to_path_buf(),
        to: dir.to_path_buf(),
        source,
    })
}

fn synced(dir: &Path) -> Result<(), RecoverError> {
    sync_dir(dir).map_err(|source| RecoverError::Move {
        from: dir.to_path_buf(),
        to: dir.to_path_buf(),
        source,
    })
}

/// `persistent` with one more entry, a configuration of only `member`, in a term past every one it saw.
fn alone(mut persistent: Persistent, member: MemberId) -> Persistent {
    let term = persistent.term.max(persistent.log.last_term()) + 1;
    let index = persistent.log.last_index() + 1;
    let payload = EntryPayload::Config(Configuration::simple([member.node()]));
    persistent.log.append(Entry { term, index, payload });
    persistent.term = term;
    persistent.voted_for = None;
    persistent
}
