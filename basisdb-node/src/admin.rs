//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Membership administration for the Raft group.

use std::net::SocketAddr;

use basisdb_proto::generated::basisdb::admin::v1::{
    AdminService, ChangeMembershipRequest, ChangeMembershipResponse, DigestRequest, DigestResponse,
    MembershipChange, MembershipRequest, MembershipResponse, RejoinRequest, RejoinResponse,
    SetMembersRequest, TransferLeadershipRequest, TransferLeadershipResponse,
};
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use dedalus_raft::{ConfigChange, NodeId};
use sha2::{Digest, Sha256};

use crate::auth::encode_hex;
use crate::command::{KvApplyResult, KvCommand, version_error};
use crate::incarnation::{MemberId, Slot};
use crate::runtime::RaftRuntime;
use crate::service::KvApi;

#[allow(refining_impl_trait)]
impl AdminService for KvApi {
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the service trait declares every call async"
    )]
    async fn membership(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, MembershipRequest>,
    ) -> ServiceResult<MembershipResponse> {
        let configuration = self.ranges.select(request.range_id)?.runtime.configuration();
        Response::ok(MembershipResponse {
            voters: configuration.voters().map(|id| id.0).collect(),
            learners: configuration.learners().map(|id| id.0).collect(),
            joint: configuration.is_joint(),
            ..Default::default()
        })
    }

    async fn change_membership(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, ChangeMembershipRequest>,
    ) -> ServiceResult<ChangeMembershipResponse> {
        let node = NodeId(request.node_id);
        let change = match request.change.as_known() {
            Some(MembershipChange::MEMBERSHIP_CHANGE_ADD_LEARNER) => ConfigChange::AddLearner(node),
            Some(MembershipChange::MEMBERSHIP_CHANGE_ADD_VOTER) => ConfigChange::AddVoter(node),
            Some(MembershipChange::MEMBERSHIP_CHANGE_REMOVE_VOTER) => {
                ConfigChange::RemoveVoter(node)
            }
            Some(MembershipChange::MEMBERSHIP_CHANGE_REMOVE_LEARNER) => {
                ConfigChange::RemoveLearner(node)
            }
            Some(MembershipChange::MEMBERSHIP_CHANGE_UNSPECIFIED) | None => {
                return Err(ConnectError::invalid_argument("membership change is unspecified"));
            }
        };
        let runtime = &self.ranges.select(request.range_id)?.runtime;
        if let ConfigChange::AddLearner(node) = change {
            route_new_node(runtime, node, request.raft_addr, request.client_addr).await?;
        }
        let index = runtime.change_membership(change).await?;
        Response::ok(ChangeMembershipResponse { index, ..Default::default() })
    }

    async fn set_members(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, SetMembersRequest>,
    ) -> ServiceResult<ChangeMembershipResponse> {
        let voters = request.voters.iter().copied().map(NodeId).collect::<Vec<_>>();
        let learners = request.learners.iter().copied().map(NodeId).collect::<Vec<_>>();
        let runtime = &self.ranges.select(request.range_id)?.runtime;
        if let Some(node) = voters.iter().chain(&learners).find(|id| !runtime.knows_peer(**id)) {
            return Err(ConnectError::invalid_argument(format!(
                "node {} has no Raft address; add it with ADD_LEARNER and raft_addr first",
                node.0
            )));
        }
        let index = runtime.set_members(voters, learners).await?;
        Response::ok(ChangeMembershipResponse { index, ..Default::default() })
    }

    async fn transfer_leadership(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, TransferLeadershipRequest>,
    ) -> ServiceResult<TransferLeadershipResponse> {
        let runtime = &self.ranges.select(request.range_id)?.runtime;
        let leader = runtime.transfer_leadership(NodeId(request.node_id)).await?;
        Response::ok(TransferLeadershipResponse {
            leader: leader.map_or(0, |id| id.0),
            ..Default::default()
        })
    }

    async fn rejoin(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, RejoinRequest>,
    ) -> ServiceResult<RejoinResponse> {
        let member = MemberId::from(NodeId(request.member_id));
        let slot = u32::try_from(request.slot).map(Slot);
        if slot != Ok(member.slot()) || member.incarnation() == 0 {
            return Err(ConnectError::invalid_argument(format!(
                "member_id {} is not an incarnation of slot {}",
                request.member_id, request.slot
            )));
        }
        let raft_addr = parse_addr("raft_addr", request.raft_addr)?;
        let client_addr = parse_addr("client_addr", request.client_addr)?;
        let runtime = &self.ranges.select(request.range_id)?.runtime;
        let index = runtime.admit(member, raft_addr, client_addr).await?;
        Response::ok(RejoinResponse { index, ..Default::default() })
    }

    async fn digest(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, DigestRequest>,
    ) -> ServiceResult<DigestResponse> {
        let state = self.ranges.select(request.range_id)?.state.read().await;
        let at = state.readable(request.revision)?;
        let pin = state.store.pin(at).map_err(version_error)?;
        // An export at its own floor holds exactly what a read there sees, and
        // replicas with one history export the same versions.
        let mut hasher = Sha256::new();
        for exported in pin.export(at) {
            let encoded = serde_json::to_vec(&exported)
                .map_err(|error| ConnectError::internal(format!("encoding a version: {error}")))?;
            hasher.update(encoded);
        }
        Response::ok(DigestResponse {
            digest: encode_hex(&hasher.finalize()),
            applied: state.applied,
            ..Default::default()
        })
    }
}

fn parse_addr(field: &str, addr: &str) -> Result<SocketAddr, ConnectError> {
    addr.parse().map_err(|_| {
        ConnectError::invalid_argument(format!("{field} is not an IP address and port"))
    })
}

/// Replicate a node's Raft and client addresses before it joins, so every
/// server can reach it once the leader starts replicating to it, and name
/// it once it leads.
async fn route_new_node(
    runtime: &RaftRuntime,
    node: NodeId,
    raft_addr: &str,
    client_addr: &str,
) -> Result<(), ConnectError> {
    if raft_addr.is_empty() && client_addr.is_empty() {
        if runtime.knows_peer(node) {
            return Ok(());
        }
        return Err(ConnectError::invalid_argument("unknown node needs raft_addr and client_addr"));
    }
    let raft_addr = parse_addr("raft_addr", raft_addr)?;
    let client_addr = parse_addr("client_addr", client_addr)?;
    let member = MemberId::from(node);
    let route = KvCommand::SetPeer { slot: member.slot(), raft_addr, client_addr, member };
    match runtime.propose(route).await? {
        KvApplyResult::SetPeer => Ok(()),
        _ => Err(ConnectError::internal("Raft peer command mismatch")),
    }
}
