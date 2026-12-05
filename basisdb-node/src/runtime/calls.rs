//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Every request async code makes of a range: a send onto the Ready loop, then a wait for its
//! answer, which becomes a client error when the loop refuses.

use basisdb_proto::generated::basisdb::kv::v1::proposal_status_response::State as ProposalState;
use basisdb_proto::generated::basisdb::kv::v1::{Compacted, NotLeader, ProposalPending};
use connectrpc::{ConnectError, ErrorDetail};
use dedalus_raft::raft::Message;
use dedalus_raft::{
    Command, ConfigChange, ConfigChangeError, LogIndex, Members, NodeId, ProposeError, Term,
    TransferError,
};
use tokio::sync::oneshot;
use tokio::time::{Duration, timeout};

use super::inputs::{Input, ProposalTicket, ProposalVerdict, Refusal, Reply};
use super::{RaftRuntime, RuntimeError};
use crate::command::{KvApplyResult, KvCommand, KvEntry};
use crate::incarnation::MemberId;
use crate::transport::MAX_COMMAND_BYTES;

/// How long a request waits for the loop's answer.
const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(5);
/// Long enough for the leader to send a new member everything committed.
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(20);
/// The Connect type name of the detail on every not-leader refusal.
const NOT_LEADER_TYPE: &str = "basisdb.kv.v1.NotLeader";
/// The Connect type name of the detail on an appended-but-unapplied proposal.
const PROPOSAL_PENDING_TYPE: &str = "basisdb.kv.v1.ProposalPending";
/// The Connect type name of the detail on a compacted proposal-status query.
const COMPACTED_TYPE: &str = "basisdb.kv.v1.Compacted";

impl RaftRuntime {
    pub(crate) fn step(&self, message: Message) -> Result<(), RuntimeError> {
        self.send(Input::Message(message))
    }

    /// Ask the Ready loop to finish its writes and stop. The other threads drain after it.
    pub(crate) fn stop(&self) {
        let _ = self.inputs.send(Input::Stop);
    }

    pub(super) fn send(&self, input: Input) -> Result<(), RuntimeError> {
        if self.failed() {
            return Err(RuntimeError::Failed);
        }
        self.inputs.send(input).map_err(|_| RuntimeError::Failed)
    }

    /// Send the loop a request and wait for its answer. A loop that ended drops the reply.
    async fn call<T>(
        &self,
        request: impl FnOnce(Reply<T>) -> Input,
        within: Duration,
        expired: &'static str,
    ) -> Result<T, ConnectError> {
        let (reply, answer) = oneshot::channel();
        self.send(request(reply)).map_err(|error| runtime_error(&error))?;
        match timeout(within, answer).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(refusal))) => Err(self.refused(refusal)),
            Ok(Err(_)) => Err(runtime_error(&RuntimeError::Failed)),
            Err(_) => Err(ConnectError::unavailable(expired)),
        }
    }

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
        let ticket = ProposalTicket::new();
        let (reply, answer) = oneshot::channel();
        self.send(Input::Propose(command, reply, Some(ticket.clone())))
            .map_err(|error| runtime_error(&error))?;
        let result = match timeout(PROPOSAL_TIMEOUT, answer).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(refusal))) => Err(self.refused(refusal)),
            Ok(Err(_)) => Err(match ticket.take_appended().await {
                Some((term, index)) => self.proposal_pending("Raft runtime failed", term, index),
                None => runtime_error(&RuntimeError::Failed),
            }),
            Err(_) => Err(match ticket.take_appended().await {
                Some((term, index)) => {
                    self.proposal_pending("Raft proposal timed out", term, index)
                }
                None => ConnectError::unavailable("Raft proposal timed out"),
            }),
        };
        if result.is_ok() {
            self.proposals.observe(started.elapsed().as_secs_f64());
        }
        result
    }

    /// Resolve whether the entry at `(term, index)` committed or was superseded,
    /// linearizably under `ReadIndex`.
    pub(crate) async fn proposal_status(
        &self,
        term: Term,
        index: LogIndex,
    ) -> Result<ProposalState, ConnectError> {
        let query = |reply| Input::ProposalStatus(term, index, reply);
        let verdict = self.call(query, PROPOSAL_TIMEOUT, "proposal status timed out").await?;
        match verdict {
            ProposalVerdict::Pending => Ok(ProposalState::STATE_PENDING),
            ProposalVerdict::Committed => Ok(ProposalState::STATE_COMMITTED),
            ProposalVerdict::Superseded => Ok(ProposalState::STATE_SUPERSEDED),
            ProposalVerdict::Compacted { snapshot_index, snapshot_term } => {
                Err(self.compacted(index, snapshot_index, snapshot_term))
            }
        }
    }

    /// Wait until a read on this leader is linearizable (§6.4): a quorum has confirmed
    /// leadership after the read began, and the state machine has applied everything committed
    /// then. The caller runs the query.
    pub(crate) async fn read_index(&self) -> Result<(), ConnectError> {
        self.call(Input::ReadIndex, PROPOSAL_TIMEOUT, "read index timed out").await
    }

    /// Propose one membership change and wait until it commits.
    pub(crate) async fn change_membership(
        &self,
        change: ConfigChange,
    ) -> Result<LogIndex, ConnectError> {
        let configure = |reply| Input::Configure(change, reply);
        self.call(configure, PROPOSAL_TIMEOUT, "membership change timed out").await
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
        let transfer = |reply| Input::Transfer(target, reply);
        self.call(transfer, PROPOSAL_TIMEOUT, "leadership transfer timed out").await
    }

    /// Wait until a learner holds everything committed when the wait began (§4.2.1:
    /// catch a new server up as a non-voting member before it votes).
    pub(crate) async fn wait_until_caught_up(&self, learner: NodeId) -> Result<(), ConnectError> {
        let caught_up = |reply| Input::CaughtUp(learner, reply);
        self.call(caught_up, CATCH_UP_TIMEOUT, "the learner did not catch up").await
    }

    fn refused(&self, refusal: Refusal) -> ConnectError {
        match refusal {
            Refusal::NotLeader(hint) => self.not_leader(hint),
            Refusal::Propose(ProposeError::NotLeader { leader_hint }) => {
                self.not_leader(leader_hint)
            }
            Refusal::Propose(ProposeError::Throttled) => {
                ConnectError::resource_exhausted("too many Raft proposals")
            }
            Refusal::Propose(error) => ConnectError::aborted(error.to_string()),
            Refusal::ConfigChange(error) => config_change_error(&error),
            Refusal::Transfer(error) => transfer_error(&error),
            Refusal::Superseded => ConnectError::aborted("Raft proposal was superseded"),
            Refusal::LeadershipChanged { term, index } => {
                self.proposal_pending("leadership changed; retry", term, index)
            }
            Refusal::Applied(error) => error,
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
        let scheme = if self.config.tls.is_some() { "https" } else { "http" };
        let client_url = client_addr.map(|addr| format!("{scheme}://{addr}"));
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

    fn proposal_pending(&self, message: &str, term: Term, index: LogIndex) -> ConnectError {
        let detail =
            ProposalPending { term, index, range_id: self.shared.range.0, ..Default::default() };
        let mut error_detail = ErrorDetail::from_message(PROPOSAL_PENDING_TYPE, &detail);
        error_detail.debug = serde_json::to_value(&detail).ok();
        ConnectError::unavailable(message).with_detail(error_detail)
    }

    fn compacted(
        &self,
        index: LogIndex,
        snapshot_index: LogIndex,
        snapshot_term: Term,
    ) -> ConnectError {
        let detail = Compacted {
            snapshot_index,
            snapshot_term,
            range_id: self.shared.range.0,
            ..Default::default()
        };
        let mut error_detail = ErrorDetail::from_message(COMPACTED_TYPE, &detail);
        error_detail.debug = serde_json::to_value(&detail).ok();
        ConnectError::out_of_range(format!(
            "log entry at index {index} was compacted; the snapshot covers through index {snapshot_index} at term {snapshot_term}"
        ))
        .with_detail(error_detail)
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

/// A stopped runtime, as after a disk error, cannot tell whether the write committed elsewhere.
pub(super) fn runtime_error(error: &RuntimeError) -> ConnectError {
    ConnectError::unavailable(format!("Raft runtime failed: {error}"))
}

/// Encode a command as the log entry the leader stamps with its wall-clock time. Session
/// expiry runs on that time, never a replica's own clock (§6.3: "the leader augments each
/// command that it appends to the Raft log with its current time").
#[expect(clippy::disallowed_types, reason = "the leader stamps proposals with wall-clock time")]
pub(super) fn encode(command: KvCommand) -> Result<Command, ConnectError> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| ConnectError::internal("system clock is before the Unix epoch"))?;
    let at_ms = u64::try_from(elapsed.as_millis())
        .map_err(|_| ConnectError::internal("system clock is past the u64 millisecond range"))?;
    postcard::to_stdvec(&KvEntry { at_ms, command })
        .map(Command)
        .map_err(|_| ConnectError::internal("failed to encode Raft command"))
}
