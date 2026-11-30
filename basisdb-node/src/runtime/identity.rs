//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Member identity across boots: clean shutdown, retiring unproven state,
//! rejoining under a new incarnation, and replacing a rejoined member on the leader.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use axum::http::Uri;
use axum::http::header::AUTHORIZATION;
use basisdb_proto::generated::basisdb::admin::v1::{AdminServiceClient, RejoinRequest};
use connectrpc::ConnectError;
use connectrpc::client::{ClientConfig, HttpClient};
use dedalus_raft::raft::Persistent;
use dedalus_raft::{ConfigChange, LogIndex, NodeId};
use fs_err as fs;
use thiserror::Error;
use tokio::time::{Duration, Instant, sleep};
use tracing::{error, info, warn};

use super::read::wait_for;
use super::{RaftRuntime, RuntimeError};
use crate::command::{KvApplyResult, KvCommand};
use crate::config::{NodeConfig, RANGES_DIR, SNAPSHOT_DIR, STALE_PREFIX, WAL_DIR};
use crate::incarnation::{Durability, MemberId, Rollback, Slot};
use crate::range::RangeId;
use crate::store::sync_dir;
use crate::token::AdminToken;

const REJOIN_INTERVAL: Duration = Duration::from_secs(1);
/// Long enough for the leader to add the learner, catch it up and swap it in.
const REJOIN_CALL_TIMEOUT: Duration = Duration::from_secs(30);
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Error)]
#[error(
    "quorum lost: members {members} restarted without stable state; stale state kept in {}",
    stale.display()
)]
pub(crate) struct QuorumLost {
    members: Slots,
    stale: PathBuf,
}

/// Slots, printed as `{1, 2}`.
#[derive(Debug)]
struct Slots(Vec<Slot>);

impl fmt::Display for Slots {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let slots = self.0.iter().map(ToString::to_string).collect::<Vec<_>>();
        write!(formatter, "{{{}}}", slots.join(", "))
    }
}

impl RaftRuntime {
    /// Persist the Raft state and return it, for the node to vouch for with
    /// every other range's. The caller has stopped every RPC and the driver,
    /// so nothing steps after the save.
    pub(crate) async fn flush(&self) -> Result<Persistent, RuntimeError> {
        self.ensure_healthy()?;
        let mut machine = self.machine.lock().await;
        self.write_queued(&mut machine).await?;
        Ok(machine.staged.persistent().clone())
    }

    pub(crate) fn member(&self) -> MemberId {
        self.member
    }

    /// On a rejoining boot, ask the other slots to admit this member until one
    /// does, then drop the retired state once every range's voting entry applies.
    /// It never bootstraps a cluster of its own.
    pub(super) async fn rejoin(self: Arc<Self>) -> Result<(), RuntimeError> {
        let (Some(retired), Durability::Rollback(rollback)) =
            (&self.retired, &self.config.durability)
        else {
            return Ok(());
        };
        while let Err(lost) = self.request_rejoin(rollback, &retired.dir).await {
            error!(error = %lost, "rejoin failed");
            *lock_std(&self.quorum_lost) = Some(lost.to_string());
            sleep(REJOIN_INTERVAL).await;
        }
        self.wait_until_voting().await;
        *lock_std(&self.quorum_lost) = None;
        if retired.rejoined() {
            let dir = retired.dir.clone();
            remove_stale(&retired.data_dir)
                .map_err(|source| RuntimeError::Retire { dir, source })?;
            info!(member = %self.member, "every range rejoined as a voter; removed stale state");
        }
        Ok(())
    }

    async fn request_rejoin(&self, rollback: &Rollback, stale: &Path) -> Result<(), QuorumLost> {
        let request = RejoinRequest {
            slot: u64::from(self.config.slot.0),
            member_id: self.member.node().0,
            raft_addr: self.config.raft_addr.to_string(),
            client_addr: self.config.client_addr.to_string(),
            range_id: self.range.0,
            ..Default::default()
        };
        let mut refused = Vec::new();
        for (slot, addr) in
            self.config.client_peers.iter().filter(|(slot, _)| **slot != self.config.slot)
        {
            match call_rejoin(*addr, request.clone(), rollback.admin_token.as_ref()).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    warn!(%slot, %error, "peer did not admit this member");
                    refused.push(*slot);
                }
            }
        }
        refused.push(self.config.slot);
        refused.sort_unstable();
        Err(QuorumLost { members: Slots(refused), stale: stale.to_path_buf() })
    }

    /// Wait until this member is a voter and the entry that made it one has applied.
    async fn wait_until_voting(&self) {
        let mut voting_by = None;
        loop {
            let notified = self.progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let machine = self.machine.lock().await;
                let node = &machine.node;
                if voting_by.is_none() && node.configuration().is_voter(self.member.node()) {
                    voting_by = Some(node.persistent().log.last_index());
                }
                if voting_by.is_some_and(|index| node.last_applied() >= index) {
                    return;
                }
            }
            notified.await;
        }
    }

    /// Replace the member serving `member`'s slot with `member` (§4.3), on the leader.
    pub(crate) async fn admit(
        &self,
        member: MemberId,
        raft_addr: SocketAddr,
        client_addr: SocketAddr,
    ) -> Result<LogIndex, ConnectError> {
        let configuration = {
            let machine = self.machine.lock().await;
            if !machine.node.is_leader() {
                return Err(self.not_leader(machine.node.leader()));
            }
            machine.node.configuration()
        };
        if configuration.is_voter(member.node()) {
            return Ok(self.machine.lock().await.node.commit_index());
        }
        if !configuration.is_learner(member.node()) {
            let newest = configuration
                .voters()
                .chain(configuration.learners())
                .map(MemberId::from)
                .filter(|known| known.slot() == member.slot())
                .map(MemberId::incarnation)
                .max();
            if let Some(newest) = newest.filter(|newest| *newest >= member.incarnation()) {
                return Err(ConnectError::failed_precondition(format!(
                    "member {member} is not newer than incarnation {newest} of its slot"
                )));
            }
            let route = KvCommand::SetPeer { slot: member.slot(), raft_addr, client_addr, member };
            let KvApplyResult::SetPeer = self.propose(route).await? else {
                return Err(ConnectError::internal("Raft peer command mismatch"));
            };
            self.change_membership(ConfigChange::AddLearner(member.node())).await?;
        }
        self.wait_until_caught_up(member.node()).await?;
        let configuration = self.configuration().await;
        let other_slots = |id: &NodeId| MemberId::from(*id).slot() != member.slot();
        let voters = configuration.voters().filter(other_slots).chain([member.node()]).collect();
        let learners = configuration.learners().filter(other_slots).collect();
        self.set_members(voters, learners).await
    }

    /// Wait until a learner holds everything committed when the wait began (§4.2.1:
    /// catch a new server up as a non-voting member before it votes).
    async fn wait_until_caught_up(&self, learner: NodeId) -> Result<(), ConnectError> {
        let deadline = Instant::now() + CATCH_UP_TIMEOUT;
        loop {
            let notified = self.progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let machine = self.machine.lock().await;
                let Some(matched) = machine.node.match_index(learner) else {
                    return Err(self.not_leader(machine.node.leader()));
                };
                if matched >= machine.node.commit_index() {
                    return Ok(());
                }
            }
            wait_for(deadline, notified, "rejoining member did not catch up").await?;
        }
    }
}

async fn call_rejoin(
    addr: SocketAddr,
    request: RejoinRequest,
    admin_token: Option<&AdminToken>,
) -> Result<(), ConnectError> {
    let uri = format!("http://{addr}")
        .parse::<Uri>()
        .map_err(|_| ConnectError::invalid_argument(format!("{addr} is not a client address")))?;
    let mut config = ClientConfig::new(uri).with_default_timeout(REJOIN_CALL_TIMEOUT);
    if let Some(token) = admin_token {
        config = config.with_default_header(AUTHORIZATION, token.header());
    }
    AdminServiceClient::new(HttpClient::plaintext(), config).rejoin(request).await?;
    Ok(())
}

/// The state a rejoining boot moved aside, removed once every range's member is a voter.
pub(crate) struct Retired {
    dir: PathBuf,
    data_dir: PathBuf,
    rejoining: AtomicUsize,
}

impl Retired {
    /// Count one more range rejoined, and say whether it was the last.
    fn rejoined(&self) -> bool {
        self.rejoining.fetch_sub(1, Ordering::AcqRel) == 1
    }
}

/// Move the node WAL and every range's snapshot into `stale-<incarnation>`, laid out as in the
/// data directory, never to be opened as Raft state.
pub(crate) fn retire(
    config: &NodeConfig,
    ranges: &[RangeId],
    incarnation: u32,
) -> Result<Arc<Retired>, RuntimeError> {
    let data_dir = PathBuf::from(config.storage.data_dir.as_str());
    let dir = config.stale_dir(incarnation);
    let moved = || -> io::Result<()> {
        fs::create_dir(&dir)?;
        let wal = config.wal_dir();
        if wal.exists() {
            fs::rename(&wal, dir.join(WAL_DIR))?;
        }
        let homes = dir.join(RANGES_DIR);
        for range in ranges {
            let range_config = config.for_range(*range);
            let snapshot = range_config.snapshot_dir();
            if snapshot.exists() {
                let home = homes.join(range.to_string());
                fs::create_dir_all(&home)?;
                fs::rename(&snapshot, home.join(SNAPSHOT_DIR))?;
                sync_dir(&home)?;
                sync_dir(Path::new(range_config.storage.data_dir.as_str()))?;
            }
        }
        if homes.exists() {
            sync_dir(&homes)?;
        }
        sync_dir(&dir)?;
        sync_dir(&data_dir)
    };
    moved().map_err(|source| RuntimeError::Retire { dir: dir.clone(), source })?;
    warn!(dir = %dir.display(), "kept unproven Raft state aside");
    Ok(Arc::new(Retired { dir, data_dir, rejoining: AtomicUsize::new(ranges.len()) }))
}

fn remove_stale(data_dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(data_dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(STALE_PREFIX) {
            fs::remove_dir_all(entry.path())?;
        }
    }
    sync_dir(data_dir)
}

pub(super) fn lock_std<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(_poisoned) => std::process::abort(),
    }
}
