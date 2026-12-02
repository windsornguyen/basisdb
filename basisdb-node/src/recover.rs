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

use std::io;
use std::path::{Path, PathBuf};

use dedalus_raft::raft::{Entry, EntryPayload, Persistent};
use dedalus_raft::{Configuration, LogIndex, Term};
use fs_err as fs;
use thiserror::Error;
use tracing::{info, warn};

use crate::config::{NodeConfig, RAFT_DIR, SNAPSHOT_DIR, STALE_PREFIX};
use crate::incarnation::{
    Durability, IncarnationError, MemberId, Reservation, Slot, configuration, digest, newest_member,
};
use crate::range::spans;
use crate::runtime::{RuntimeError, restore_snapshot};
use crate::snapshot::{SnapshotError, current_path, read_meta};
use crate::store::{RaftStore, StoreError, sync_dir};

#[derive(Debug, Error)]
pub(crate) enum RecoverError {
    #[error("{data_dir} holds no Raft state to recover")]
    NoState { data_dir: PathBuf },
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
    /// The directory whose Raft state was kept.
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
    let mut config = config.clone();
    config.durability = config.durability.with_key(config.encryption.as_ref());
    let config = &config;
    let mut chosen = Vec::new();
    for (range, _) in spans(&config.split_keys)? {
        let range_config = config.for_range(range);
        let candidate = most_advanced(
            &PathBuf::from(range_config.storage.data_dir.as_str()),
            config.encryption.as_ref(),
        )?;
        chosen.push((range_config, candidate));
    }
    let reservation = match &config.durability {
        Durability::Stable => None,
        Durability::Rollback(rollback) => Some(rollback.counter.reserve(config.slot).await?),
    };
    let member = if let Some(Reservation { member, .. }) = &reservation {
        *member
    } else {
        local_member(config.slot, &chosen)?
    };
    let mut recovered = Vec::with_capacity(chosen.len());
    let mut states = Vec::with_capacity(chosen.len());
    for (range_config, candidate) in chosen {
        let (range, persistent) = recover(&range_config, candidate, member)?;
        recovered.push(range);
        states.push(persistent);
    }
    if let (Some(reservation), Durability::Rollback(rollback)) = (reservation, &config.durability) {
        rollback.counter.vouch(reservation, &digest(&states)?).await?;
    }
    Ok(recovered)
}

/// On a stable disk, the next member of the slot after the newest any range names.
fn local_member(slot: Slot, chosen: &[(NodeConfig, Candidate)]) -> Result<MemberId, RecoverError> {
    let mut newest = MemberId::first(slot);
    for (range_config, candidate) in chosen {
        let member = next_local_member(range_config, &candidate.persistent)?;
        if member.incarnation() > newest.incarnation() {
            newest = member;
        }
    }
    Ok(newest)
}

/// Rewrite one range's chosen state as a one-voter cluster of `member`.
fn recover(
    config: &NodeConfig,
    chosen: Candidate,
    member: MemberId,
) -> Result<(Recovered, Persistent), RecoverError> {
    let data_dir = PathBuf::from(config.storage.data_dir.as_str());
    let (last_term, last_index) = chosen.position();
    if chosen.home != data_dir {
        make_live(&data_dir, &chosen.home, member)?;
    }
    let persistent = alone(chosen.persistent, member);
    let raft_dir = config.raft_dir();
    let store_error = |source| RecoverError::Store { dir: raft_dir.clone(), source };
    let mut store =
        RaftStore::open_encrypted(&raft_dir, Persistent::default(), config.encryption.as_ref())
            .map_err(store_error)?;
    store.save(&persistent).map_err(store_error)?;
    warn!(%member, last_index, last_term, from = %chosen.home.display(), "forced a new cluster");
    let recovered = Recovered { member, from: chosen.home, last_index, last_term };
    Ok((recovered, store.persistent().clone()))
}

/// The live state and every retired one, by (last log term, last log index). A tie keeps the live one.
fn most_advanced(
    data_dir: &Path,
    key: Option<&basisdb_crypto::ClusterKey>,
) -> Result<Candidate, RecoverError> {
    let mut homes = vec![data_dir.to_path_buf()];
    let mut stale = Vec::new();
    for entry in fs::read_dir(data_dir).map_err(|source| RecoverError::Store {
        dir: data_dir.to_path_buf(),
        source: source.into(),
    })? {
        let entry = entry.map_err(|source| RecoverError::Store {
            dir: data_dir.to_path_buf(),
            source: source.into(),
        })?;
        if entry.file_name().to_string_lossy().starts_with(STALE_PREFIX) {
            stale.push(entry.path());
        }
    }
    stale.sort();
    homes.extend(stale);
    let mut best: Option<Candidate> = None;
    for home in homes {
        let Some(candidate) = load(&home, key)? else {
            continue;
        };
        info!(dir = %home.display(), position = ?candidate.position(), "found Raft state");
        if best.as_ref().is_none_or(|best| candidate.position() > best.position()) {
            best = Some(candidate);
        }
    }
    best.filter(|best| best.position() > (0, 0))
        .ok_or_else(|| RecoverError::NoState { data_dir: data_dir.to_path_buf() })
}

/// The Raft state in `home`, brought up to its snapshot as a boot would.
fn load(
    home: &Path,
    key: Option<&basisdb_crypto::ClusterKey>,
) -> Result<Option<Candidate>, RecoverError> {
    let raft = home.join(RAFT_DIR);
    if !raft.exists() {
        return Ok(None);
    }
    let store = RaftStore::open_encrypted(&raft, Persistent::default(), key)
        .map_err(|source| RecoverError::Store { dir: raft.clone(), source })?;
    let mut persistent = store.persistent().clone();
    drop(store);
    let snapshot = current_path(&home.join(SNAPSHOT_DIR));
    if snapshot.exists() {
        restore_snapshot(&mut persistent, read_meta(&snapshot, key)?)?;
    }
    Ok(Some(Candidate { home: home.to_path_buf(), persistent }))
}

/// On a stable disk, the member after the newest incarnation of this slot the state names.
fn next_local_member(
    config: &NodeConfig,
    persistent: &Persistent,
) -> Result<MemberId, IncarnationError> {
    let slot = config.slot;
    let newest = newest_member(slot, &configuration(persistent)).unwrap_or(MemberId::first(slot));
    let incarnation =
        newest.incarnation().checked_add(1).ok_or(IncarnationError::Exhausted { slot })?;
    Ok(MemberId::new(slot, incarnation))
}

/// Keep the live state as `stale-recover-<incarnation>` and move the chosen one into its place.
fn make_live(data_dir: &Path, chosen: &Path, member: MemberId) -> Result<(), RecoverError> {
    let aside = data_dir.join(format!("{STALE_PREFIX}recover-{}", member.incarnation()));
    let moved = |from: &Path, to: &Path| {
        fs::rename(from, to).map_err(|source| RecoverError::Move {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            source,
        })
    };
    let create = fs::create_dir(&aside);
    create.map_err(|source| RecoverError::Move {
        from: data_dir.to_path_buf(),
        to: aside.clone(),
        source,
    })?;
    for name in [RAFT_DIR, SNAPSHOT_DIR] {
        let live = data_dir.join(name);
        if live.exists() {
            moved(&live, &aside.join(name))?;
        }
        let retired = chosen.join(name);
        if retired.exists() {
            moved(&retired, &live)?;
        }
    }
    for dir in [aside.as_path(), chosen, data_dir] {
        sync_dir(dir).map_err(|source| RecoverError::Move {
            from: chosen.to_path_buf(),
            to: data_dir.to_path_buf(),
            source,
        })?;
    }
    Ok(())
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
