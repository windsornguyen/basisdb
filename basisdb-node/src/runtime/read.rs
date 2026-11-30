//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Linearizable reads and membership changes, each a request the Ready loop answers.

use connectrpc::ConnectError;
use dedalus_raft::{ConfigChange, LogIndex, Members, NodeId};
use tokio::sync::oneshot;

use super::{PROPOSAL_TIMEOUT, RaftRuntime};
use super::inputs::Input;
use super::propose::config_change_error;

impl RaftRuntime {
    /// Wait until a read on this leader is linearizable (§6.4): a quorum has
    /// confirmed leadership after the read began (step 3), and the state machine
    /// has applied everything committed at that point (step 4). The caller then
    /// runs the query (step 5).
    pub(crate) async fn read_index(&self) -> Result<(), ConnectError> {
        let (reply, answer) = oneshot::channel();
        self.ask(Input::ReadIndex(reply))?;
        self.await_answer(answer, PROPOSAL_TIMEOUT, "read index timed out").await
    }

    /// Propose one membership change and wait until it commits.
    pub(crate) async fn change_membership(
        &self,
        change: ConfigChange,
    ) -> Result<LogIndex, ConnectError> {
        let (reply, answer) = oneshot::channel();
        self.ask(Input::Configure(change, reply))?;
        self.await_answer(answer, PROPOSAL_TIMEOUT, "membership change timed out").await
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
        let (reply, answer) = oneshot::channel();
        self.ask(Input::Transfer(target, reply))?;
        self.await_answer(answer, PROPOSAL_TIMEOUT, "leadership transfer timed out").await
    }
}
