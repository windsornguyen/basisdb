//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Client proposals, and the client errors the Ready loop's refusals become.

use basisdb_proto::generated::basisdb::kv::v1::NotLeader;
use connectrpc::{ConnectError, ErrorDetail};
use dedalus_raft::{ConfigChangeError, NodeId, ProposeError, TransferError};
use tokio::sync::oneshot;
use tokio::time::{Duration, timeout};

use super::inputs::{Input, Refusal};
use super::{Answer, PROPOSAL_TIMEOUT, RaftRuntime, RuntimeError, encode, runtime_connect_error};
use crate::command::{KvApplyResult, KvCommand};
use crate::incarnation::MemberId;
use crate::transport::MAX_COMMAND_BYTES;

/// The Connect type name of the detail on every not-leader refusal.
const NOT_LEADER_TYPE: &str = "basisdb.kv.v1.NotLeader";

impl RaftRuntime {
    /// Propose a command and wait for the result of the entry that applied it.
    pub(crate) async fn propose(&self, command: KvCommand) -> Result<KvApplyResult, ConnectError> {
        let started = tokio::time::Instant::now();
        let command = encode(command)?;
        // An entry no message can carry would stall replication at its index for good.
        if command.0.len() > MAX_COMMAND_BYTES {
            return Err(ConnectError::invalid_argument(format!(
                "the request encodes to a {}-byte log entry, over the limit of {MAX_COMMAND_BYTES} bytes",
                command.0.len()
            )));
        }
        let (reply, answer) = oneshot::channel();
        self.ask(Input::Propose(command, reply))?;
        let result = self.await_answer(answer, PROPOSAL_TIMEOUT, "Raft proposal timed out").await;
        if result.is_ok() {
            self.proposals.observe(started.elapsed().as_secs_f64());
        }
        result
    }

    /// Send the Ready loop a request whose answer the caller awaits.
    pub(super) fn ask(&self, input: Input) -> Result<(), ConnectError> {
        self.send(input).map_err(|error| runtime_connect_error(&error))
    }

    /// Wait for the loop's answer. A loop that ended drops the reply.
    pub(super) async fn await_answer<T>(
        &self,
        answer: Answer<T>,
        within: Duration,
        expired: &'static str,
    ) -> Result<T, ConnectError> {
        match timeout(within, answer).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(refusal))) => Err(self.refused(refusal)),
            Ok(Err(_)) => Err(runtime_connect_error(&RuntimeError::Failed)),
            Err(_) => Err(ConnectError::unavailable(expired)),
        }
    }

    fn refused(&self, refusal: Refusal) -> ConnectError {
        match refusal {
            Refusal::NotLeader(hint) => self.not_leader(hint),
            Refusal::Propose(error) => self.propose_error(&error),
            Refusal::ConfigChange(error) => config_change_error(&error),
            Refusal::Transfer(error) => transfer_error(&error),
            Refusal::Superseded => ConnectError::aborted("Raft proposal was superseded"),
            Refusal::LeadershipChanged => ConnectError::unavailable("leadership changed; retry"),
            Refusal::Applied(error) => error,
        }
    }

    fn propose_error(&self, error: &ProposeError) -> ConnectError {
        match error {
            ProposeError::NotLeader { leader_hint } => self.not_leader(*leader_hint),
            ProposeError::Throttled => ConnectError::resource_exhausted("too many Raft proposals"),
            ProposeError::TransferInProgress => ConnectError::aborted(error.to_string()),
        }
    }

    /// Refuse as a follower, naming the leader's slot and client API as a typed detail.
    pub(crate) fn not_leader(&self, leader_hint: Option<NodeId>) -> ConnectError {
        let range = self.shared.range;
        let slot = leader_hint.map(|leader| MemberId::from(leader).slot());
        let client_addr = match self.shared.clients.read() {
            Ok(clients) => slot.and_then(|slot| clients.get(&slot).copied()),
            Err(_poisoned) => std::process::abort(),
        };
        let client_url = client_addr.map(|addr| format!("http://{addr}"));
        let message = match (slot, &client_url) {
            (Some(slot), Some(url)) => {
                format!("not leader of range {range}; the leader is node {slot} at {url}")
            }
            (Some(slot), None) => format!("not leader of range {range}; the leader is node {slot}"),
            (None, _) => format!("not leader of range {range}; no leader is known"),
        };
        let detail = NotLeader {
            slot: slot.map_or(0, |slot| u64::from(slot.0)),
            client_url: client_url.unwrap_or_default(),
            range_id: range.0,
            ..Default::default()
        };
        let mut error_detail = ErrorDetail::from_message(NOT_LEADER_TYPE, &detail);
        error_detail.debug = serde_json::to_value(&detail).ok();
        ConnectError::failed_precondition(message).with_detail(error_detail)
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

pub(super) fn config_change_error(error: &ConfigChangeError) -> ConnectError {
    match error {
        ConfigChangeError::ChangeInProgress => ConnectError::aborted(error.to_string()),
        ConfigChangeError::CurrentTermNotCommitted => ConnectError::unavailable(error.to_string()),
        _ => ConnectError::failed_precondition(error.to_string()),
    }
}

// Session expiry runs on the time the leader stamps into each entry, never a replica's own clock
// (§6.3: "the leader augments each command that it appends to the Raft log with its current time").
#[expect(clippy::disallowed_types, reason = "the leader stamps proposals with wall-clock time")]
pub(super) fn unix_time_ms() -> Result<u64, ConnectError> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| ConnectError::internal("system clock is before the Unix epoch"))?;
    u64::try_from(elapsed.as_millis())
        .map_err(|_| ConnectError::internal("system clock is past the u64 millisecond range"))
}
