//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Linearizable reads and membership changes, which wait on runtime progress.

use std::sync::Arc;

use basisdb_mvcc::Store;
use connectrpc::ConnectError;
use dedalus_raft::{
    ConfigChange, ConfigChangeError, LogIndex, Members, NodeId, ReadIndexError, TransferError,
};
use tokio::time::{Instant, timeout_at};

use super::{PROPOSAL_TIMEOUT, RaftRuntime, RuntimeError, runtime_connect_error};

impl RaftRuntime {
    /// Key and value bytes the store holds, without waiting on the applier.
    pub(crate) fn store_bytes(&self) -> u64 {
        match self.store.read() {
            Ok(store) => store.bytes(),
            Err(_poisoned) => std::process::abort(),
        }
    }

    pub(super) fn replace_store(&self, store: Arc<Store>) {
        match self.store.write() {
            Ok(mut current) => *current = store,
            Err(_poisoned) => std::process::abort(),
        }
    }

    /// Wait until a read on this leader is linearizable (§6.4): a quorum has
    /// confirmed leadership after the read began (step 3), and the state machine
    /// has applied everything committed at that point (step 4). The caller then
    /// runs the query (step 5).
    pub(crate) async fn read_index(&self) -> Result<(), ConnectError> {
        if self.failed() {
            return Err(runtime_connect_error(&RuntimeError::Failed));
        }
        let deadline = Instant::now() + PROPOSAL_TIMEOUT;
        let read = loop {
            let notified = self.progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut machine = self.machine.lock().await;
                match machine.node.request_read_index() {
                    Ok((read, effects)) => {
                        self.dispatch(&mut machine, effects, true).map_err(|error| {
                            let error = self.fail(error);
                            runtime_connect_error(&error)
                        })?;
                        break read;
                    }
                    // A round already in flight began before this read, so its
                    // index could miss writes that finished since. A new leader
                    // waits for its no-op to commit (§6.4 step 1). Either way,
                    // wait for progress and start a round of our own.
                    Err(
                        ReadIndexError::ReadInProgress { .. }
                        | ReadIndexError::CurrentTermNotCommitted,
                    ) => {}
                    // Figure 6.1, ClientQuery step 1: NOT_LEADER with a hint (§6.2).
                    Err(ReadIndexError::NotLeader { leader_hint }) => {
                        return Err(self.not_leader(leader_hint));
                    }
                }
            }
            wait_for(deadline, notified, "read index timed out").await?;
        };
        loop {
            let notified = self.progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let machine = self.machine.lock().await;
                if machine.node.read_index_ready(read) {
                    return Ok(());
                }
                if !machine.node.is_leader() {
                    return Err(self.not_leader(machine.node.leader()));
                }
            }
            wait_for(deadline, notified, "read index timed out").await?;
        }
    }

    /// Propose one membership change and wait until it commits.
    pub(crate) async fn change_membership(
        &self,
        change: ConfigChange,
    ) -> Result<LogIndex, ConnectError> {
        if self.failed() {
            return Err(runtime_connect_error(&RuntimeError::Failed));
        }
        let deadline = Instant::now() + PROPOSAL_TIMEOUT;
        let index = {
            let mut machine = self.machine.lock().await;
            let (index, effects) = match machine.node.propose_config_change(&change) {
                Ok(proposed) => proposed,
                Err(ConfigChangeError::NotLeader) => {
                    return Err(self.not_leader(machine.node.leader()));
                }
                Err(error) => return Err(config_change_error(&error)),
            };
            self.dispatch(&mut machine, effects, true).map_err(|error| {
                let error = self.fail(error);
                runtime_connect_error(&error)
            })?;
            index
        };
        loop {
            let notified = self.progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let machine = self.machine.lock().await;
                if machine.node.commit_index() >= index {
                    return Ok(index);
                }
                if !machine.node.is_leader() {
                    return Err(self.not_leader(machine.node.leader()));
                }
            }
            wait_for(deadline, notified, "membership change timed out").await?;
        }
    }

    /// Replace the voters and learners, through joint consensus when more than one voter changes.
    pub(crate) async fn set_members(
        &self,
        voters: Vec<NodeId>,
        learners: Vec<NodeId>,
    ) -> Result<LogIndex, ConnectError> {
        let members =
            Members::new(voters, learners).map_err(|error| config_change_error(&error))?;
        self.change_membership(ConfigChange::SetMembers(members)).await
    }

    /// Hand leadership to `target` and wait until this node steps down.
    pub(crate) async fn transfer_leadership(
        &self,
        target: NodeId,
    ) -> Result<Option<NodeId>, ConnectError> {
        if self.failed() {
            return Err(runtime_connect_error(&RuntimeError::Failed));
        }
        let deadline = Instant::now() + PROPOSAL_TIMEOUT;
        {
            let mut machine = self.machine.lock().await;
            let effects = match machine.node.transfer_leadership(target) {
                Ok(effects) => effects,
                Err(TransferError::NotLeader) => return Err(self.not_leader(machine.node.leader())),
                Err(error) => return Err(transfer_error(&error)),
            };
            self.dispatch(&mut machine, effects, true).map_err(|error| {
                let error = self.fail(error);
                runtime_connect_error(&error)
            })?;
        }
        loop {
            let notified = self.progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let machine = self.machine.lock().await;
                if !machine.node.is_leader() {
                    return Ok(machine.node.leader());
                }
            }
            wait_for(deadline, notified, "leadership transfer timed out").await?;
        }
    }
}

fn transfer_error(error: &TransferError) -> ConnectError {
    match error {
        TransferError::TransferInProgress => ConnectError::aborted(error.to_string()),
        TransferError::TargetIsSelf => ConnectError::invalid_argument(error.to_string()),
        TransferError::NotLeader | TransferError::TargetNotVoter => {
            ConnectError::failed_precondition(error.to_string())
        }
    }
}

fn config_change_error(error: &ConfigChangeError) -> ConnectError {
    match error {
        ConfigChangeError::ChangeInProgress => ConnectError::aborted(error.to_string()),
        ConfigChangeError::CurrentTermNotCommitted => ConnectError::unavailable(error.to_string()),
        _ => ConnectError::failed_precondition(error.to_string()),
    }
}

/// Wait for the next step of the runtime, or fail once the deadline passes.
pub(super) async fn wait_for(
    deadline: Instant,
    notified: std::pin::Pin<&mut tokio::sync::futures::Notified<'_>>,
    expired: &'static str,
) -> Result<(), ConnectError> {
    timeout_at(deadline, notified).await.map_err(|_| ConnectError::unavailable(expired))
}
