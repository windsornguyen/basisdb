//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Member identity across boots: the state a clean shutdown vouches for, rejoining under a new
//! incarnation, and which peer messages are this member's to step.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use basisdb_proto::generated::basisdb::admin::v1::RejoinRequest;
use dedalus_raft::NodeId;
use dedalus_raft::raft::{Message, Persistent};
use thiserror::Error;
use tokio::time::{Duration, sleep};
use tracing::{error, info, warn};

use super::boot::remove_stale;
use super::{RaftRuntime, RuntimeError};
use crate::incarnation::{Durability, MemberId, Rollback};

const REJOIN_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Error)]
pub(crate) enum MessageError {
    #[error("Raft message addressed to {actual}, expected {expected}")]
    WrongRecipient { expected: NodeId, actual: NodeId },
    #[error("Raft message claims this node's slot as its sender")]
    SelfMessage,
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

    /// Check a signed message from the peer at `sender`, its advertised Raft address.
    pub(crate) fn validate_message(
        &self,
        message: &Message,
        sender: SocketAddr,
    ) -> Result<(), MessageError> {
        let (expected, from) = (self.member.node(), MemberId::from(message.from).slot());
        if message.to != expected {
            return Err(MessageError::WrongRecipient { expected, actual: message.to });
        }
        if from == self.member.slot() {
            return Err(MessageError::SelfMessage);
        }
        // A sender the log has not routed yet, such as a leader that joined while this node
        // was down, is answered where it says it listens. Raft decides whether to heed it.
        self.shared.transport.route_reply(from, sender);
        Ok(())
    }

    /// On a rejoining boot, ask the other slots to admit this member until one does, then drop
    /// the retired state once this member's voting entry applies. It never bootstraps a cluster
    /// of its own.
    pub(super) async fn rejoin(self: Arc<Self>) -> Result<(), RuntimeError> {
        let (Some(stale), Durability::Rollback(rollback)) = (self.stale, &self.config.durability)
        else {
            return Ok(());
        };
        let stale = self.config.stale_dir(stale);
        while let Err(refused) = self.request_rejoin(rollback).await {
            let lost = format!(
                "quorum lost: members {refused} restarted without stable state; stale state kept in {}",
                stale.display()
            );
            error!(error = %lost, "rejoin failed");
            self.lose_quorum(Some(lost));
            sleep(REJOIN_INTERVAL).await;
        }
        let member = self.member.node();
        let mut status = self.status();
        let voting = status.wait_for(|status| status.configuration.is_voter(member)).await;
        if let Ok(by) = voting.map(|status| status.last_index) {
            let _ = status.wait_for(|status| status.applied >= by).await;
        }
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

    /// Ask every other slot to admit this member. Refused, it names the slots that did not
    /// admit it, this one included, as `{1, 2}`.
    async fn request_rejoin(&self, rollback: &Rollback) -> Result<(), String> {
        let request = RejoinRequest {
            slot: u64::from(self.config.slot.0),
            member_id: self.member.node().0,
            raft_addr: self.config.raft_addr.to_string(),
            client_addr: self.config.client_addr.to_string(),
            range_id: self.shared.range.0,
            meta_range: self.shared.range == crate::range::META_RANGE,
            ..Default::default()
        };
        let mut refused = Vec::new();
        for (slot, addr) in
            self.config.client_peers.iter().filter(|(slot, _)| **slot != self.config.slot)
        {
            match crate::admin::call_rejoin(
                *addr,
                request.clone(),
                rollback.admin_token.as_ref(),
                self.config.tls.as_deref(),
            )
            .await
            {
                Ok(()) => return Ok(()),
                Err(error) => {
                    warn!(%slot, %error, "peer did not admit this member");
                    refused.push(*slot);
                }
            }
        }
        refused.push(self.config.slot);
        refused.sort_unstable();
        let slots: Vec<String> = refused.iter().map(ToString::to_string).collect();
        Err(format!("{{{}}}", slots.join(", ")))
    }
}

pub(crate) fn lock_std<T>(mutex: &StdMutex<T>) -> StdMutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(_poisoned) => std::process::abort(),
    }
}
