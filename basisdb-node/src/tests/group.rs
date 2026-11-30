//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Nodes of one Raft group as a client that follows the leader sees them.

use std::future::Future;
use std::sync::Arc;

use anyhow::{Result, bail};
use connectrpc::{ConnectError, ErrorCode};

use super::wait_for_cluster_leader;
use crate::command::{KvApplyResult, KvCommand};
use crate::runtime::RaftRuntime;

/// How often a call follows leadership before the test gives up.
const MOVES: usize = 20;

/// Some nodes of one Raft group. Each call goes to whichever of them leads,
/// and again to each new leader while the reply says leadership moved, as a
/// client following `NotLeader` would. A command that carries a session
/// applies once however often it is sent (§6.3).
pub(super) struct Group {
    runtimes: Vec<Arc<RaftRuntime>>,
    nodes: Vec<usize>,
}

impl Group {
    /// `runtimes` holds one runtime per node, of which `nodes` serve.
    pub(super) fn new(runtimes: &[Arc<RaftRuntime>], nodes: &[usize]) -> Self {
        Self { runtimes: runtimes.to_vec(), nodes: nodes.to_vec() }
    }

    /// The group's runtime on `node`.
    pub(super) fn runtime(&self, node: usize) -> &RaftRuntime {
        &self.runtimes[node]
    }

    /// The runtimes backing this group and the indices that serve in it.
    pub(super) fn members(&self) -> (&[Arc<RaftRuntime>], &[usize]) {
        (&self.runtimes, &self.nodes)
    }

    pub(super) async fn leader(&self) -> Result<usize> {
        wait_for_cluster_leader(&self.runtimes, &self.nodes).await
    }

    /// Run `call` on the leader's node.
    pub(super) async fn call<T, F, Fut>(&self, call: F) -> Result<Result<T, ConnectError>>
    where
        F: Fn(usize) -> Fut,
        Fut: Future<Output = Result<T, ConnectError>>,
    {
        for _ in 0..MOVES {
            let leader = self.leader().await?;
            match call(leader).await {
                Err(error) if moved(&error) => {}
                result => return Ok(result),
            }
        }
        bail!("the leader kept moving")
    }

    pub(super) async fn propose(&self, command: KvCommand) -> Result<KvApplyResult> {
        Ok(self.call(|leader| self.runtimes[leader].propose(command.clone())).await??)
    }
}

/// The refused node no longer leads, or leadership changed before the call
/// committed, so the call may still land on the new leader.
fn moved(error: &ConnectError) -> bool {
    error.code == ErrorCode::Unavailable
        || error.message.as_deref().is_some_and(|message| message.starts_with("not leader"))
}
