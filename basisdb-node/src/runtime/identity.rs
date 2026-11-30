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
use tokio::time::{Duration, sleep};
use tracing::{error, info, warn};

use super::inputs::Input;
use super::{RaftRuntime, RuntimeError};
use crate::command::{KvApplyResult, KvCommand};
use crate::config::{NodeConfig, STALE_PREFIX};
use crate::incarnation::{Durability, MemberId, Rollback, Slot};
use crate::store::sync_dir;
use crate::token::AdminToken;

const REJOIN_INTERVAL: Duration = Duration::from_secs(1);
/// Long enough for the leader to add the learner, catch it up and swap it in.
const REJOIN_CALL_TIMEOUT: Duration = Duration::from_secs(30);
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(20);
const CAUGHT_UP: &str = "rejoining member did not catch up";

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
    /// The durable Raft state, for the node to vouch for with every other range's. A runtime
    /// that never ran writes its state now. One that ran returns what its Ready loop left once
    /// it ends, and a crashed or failed one has nothing to vouch for.
    pub(crate) async fn flush(&self) -> Result<Persistent, RuntimeError> {
        if let Some(parked) = lock_std(&self.parked).as_mut() {
            let record = parked.staged.stage(parked.node.persistent())?;
            parked.wal.write(&record)?;
            return Ok(parked.staged.persistent().clone());
        }
        self.ended().await;
        lock_std(&self.shared.stopped).clone().ok_or(RuntimeError::Failed)
    }

    pub(crate) fn member(&self) -> MemberId {
        self.member
    }

    /// On a rejoining boot, ask the other slots to admit this member until one
    /// does, then drop the retired state once this member's voting entry applies.
    /// It never bootstraps a cluster of its own.
    pub(super) async fn rejoin(self: Arc<Self>) -> Result<(), RuntimeError> {
        let (Some(stale), Durability::Rollback(rollback)) = (self.stale, &self.config.durability)
        else {
            return Ok(());
        };
        let stale = self.config.stale_dir(stale);
        while let Err(lost) = self.request_rejoin(rollback, &stale).await {
            error!(error = %lost, "rejoin failed");
            self.lose_quorum(Some(lost.to_string()));
            sleep(REJOIN_INTERVAL).await;
        }
        self.wait_until_voting().await;
        remove_stale(&self.config).map_err(|source| RuntimeError::Retire { dir: stale, source })?;
        self.lose_quorum(None);
        info!(member = %self.member, "rejoined as a voter and removed stale state");
        Ok(())
    }

    /// Record why this member cannot serve, and wake status watchers to read the new mode.
    fn lose_quorum(&self, lost: Option<String>) {
        *lock_std(&self.quorum_lost) = lost;
        self.shared.status.send_modify(|_| {});
    }

    async fn request_rejoin(&self, rollback: &Rollback, stale: &Path) -> Result<(), QuorumLost> {
        let request = RejoinRequest {
            slot: u64::from(self.config.slot.0),
            member_id: self.member.node().0,
            raft_addr: self.config.raft_addr.to_string(),
            client_addr: self.config.client_addr.to_string(),
            range_id: self.shared.range.0,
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
        let member = self.member.node();
        let mut status = self.status();
        let voting = status.wait_for(|status| status.configuration.is_voter(member)).await;
        let Ok(by) = voting.map(|status| status.last_index) else { return };
        let _ = status.wait_for(|status| status.applied >= by).await;
    }

    /// Replace the member serving `member`'s slot with `member` (§4.3), on the leader.
    pub(crate) async fn admit(
        &self,
        member: MemberId,
        raft_addr: SocketAddr,
        client_addr: SocketAddr,
    ) -> Result<LogIndex, ConnectError> {
        let (configuration, commit) = {
            let status = self.shared.status.borrow();
            if status.role != "leader" {
                return Err(self.not_leader(status.leader));
            }
            (status.configuration.clone(), status.commit)
        };
        if configuration.is_voter(member.node()) {
            return Ok(commit);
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
        let configuration = self.configuration();
        let other_slots = |id: &NodeId| MemberId::from(*id).slot() != member.slot();
        let voters = configuration.voters().filter(other_slots).chain([member.node()]).collect();
        let learners = configuration.learners().filter(other_slots).collect();
        self.set_members(voters, learners).await
    }

    /// Wait until a learner holds everything committed when the wait began (§4.2.1:
    /// catch a new server up as a non-voting member before it votes).
    pub(crate) async fn wait_until_caught_up(&self, learner: NodeId) -> Result<(), ConnectError> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.ask(Input::CaughtUp(learner, reply))?;
        self.await_answer(answer, CATCH_UP_TIMEOUT, CAUGHT_UP).await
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

/// Move the state an unproven boot found into `stale-<incarnation>`, never to be opened as Raft state.
pub(super) fn retire(config: &NodeConfig, incarnation: u32) -> Result<(), RuntimeError> {
    let dir = config.stale_dir(incarnation);
    let moved = || -> io::Result<()> {
        fs::create_dir(&dir)?;
        for current in [config.raft_dir(), config.snapshot_dir()] {
            if let Some(name) = current.file_name().filter(|_| current.exists()) {
                fs::rename(&current, dir.join(name))?;
            }
        }
        sync_dir(&dir)?;
        sync_dir(Path::new(config.storage.data_dir.as_str()))
    };
    moved().map_err(|source| RuntimeError::Retire { dir: dir.clone(), source })?;
    warn!(dir = %dir.display(), "kept unproven Raft state aside");
    Ok(())
}

fn remove_stale(config: &NodeConfig) -> io::Result<()> {
    let data_dir = Path::new(config.storage.data_dir.as_str());
    for entry in fs::read_dir(data_dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(STALE_PREFIX) {
            fs::remove_dir_all(entry.path())?;
        }
    }
    sync_dir(data_dir)
}

pub(crate) fn lock_std<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(_poisoned) => std::process::abort(),
    }
}
