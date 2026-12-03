//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Membership administration for the Raft group.

use std::net::SocketAddr;
use std::time::Duration;

use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderValue, Uri};
use basisdb_proto::generated::basisdb::admin::v1::{
    AdminService, AdminServiceClient, BumpRangeGenerationRequest, BumpRangeGenerationResponse,
    ChangeMembershipRequest, ChangeMembershipResponse, DigestRequest, DigestResponse,
    FenceRangeWritesRequest, FenceRangeWritesResponse, MembershipChange, MembershipRequest,
    MembershipResponse, RejoinRequest, RejoinResponse, SetMembersRequest,
    TransferLeadershipRequest, TransferLeadershipResponse,
};
use connectrpc::client::{ClientConfig, HttpClient};
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use dedalus_raft::{ConfigChange, LogIndex, NodeId};
use sha2::{Digest, Sha256};

use crate::auth::encode_hex;
use crate::command::{KvApplyResult, KvCommand, storage_error};
use crate::incarnation::{MemberId, Slot};
use crate::runtime::RaftRuntime;
use crate::service::KvApi;
use crate::token::AdminToken;
use crate::transport::PeerTransport;

/// Long enough for the leader to add the learner, catch it up and swap it in.
const REJOIN_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// An automatic rejoin may be forwarded once, using the receiver's applied peer addresses.
const FOLLOW_REJOIN: &str = "basisdb-follow-rejoin";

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
        let status = self.ranges.select(request.range_id)?.runtime.status();
        let configuration = status.borrow().configuration.clone();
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
            let transport = self.ranges.transport();
            route_new_node(runtime, transport, node, request.raft_addr, request.client_addr)
                .await?;
        }
        if let ConfigChange::AddVoter(node) = change {
            require_metadata_voter(self, node)?;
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
        let transport = self.ranges.transport();
        if let Some(node) = voters.iter().chain(&learners).find(|id| !transport.contains(**id)) {
            return Err(ConnectError::invalid_argument(format!(
                "node {} has no Raft address; add it with ADD_LEARNER and raft_addr first",
                node.0
            )));
        }
        for node in &voters {
            require_metadata_voter(self, *node)?;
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
        ctx: RequestContext,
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
        let range = if request.meta_range {
            if request.range_id != 0 {
                return Err(ConnectError::invalid_argument("metadata rejoin must name range zero"));
            }
            self.ranges.meta().ok_or_else(|| ConnectError::not_found("metadata range is absent"))?
        } else {
            self.ranges.select(request.range_id)?
        };
        let runtime = &range.runtime;
        if ctx.headers().contains_key(FOLLOW_REJOIN)
            && let Some(addr) = rejoin_leader_address(runtime)
        {
            let authorization = ctx.headers().get(AUTHORIZATION).cloned().map(|mut value| {
                value.set_sensitive(true);
                value
            });
            let response = send_rejoin(
                addr,
                request.to_owned_message(),
                authorization,
                runtime.config().tls.as_deref(),
                false,
            )
            .await?;
            return Response::ok(response);
        }
        if !request.meta_range {
            require_metadata_voter(self, member.node())?;
        }
        let index = admit(runtime, member, raft_addr, client_addr).await?;
        Response::ok(RejoinResponse { index, ..Default::default() })
    }

    async fn bump_range_generation(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, BumpRangeGenerationRequest>,
    ) -> ServiceResult<BumpRangeGenerationResponse> {
        let generation = crate::meta::bump_generation(
            &self.ranges,
            crate::range::RangeId(request.range_id),
            request.expected_generation,
        )
        .await?;
        Response::ok(BumpRangeGenerationResponse { generation, ..Default::default() })
    }

    async fn fence_range_writes(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, FenceRangeWritesRequest>,
    ) -> ServiceResult<FenceRangeWritesResponse> {
        if request.range_id == 0 || request.generation == 0 {
            return Err(ConnectError::invalid_argument(
                "a data range and its generation are required",
            ));
        }
        let range = self.ranges.select(request.range_id)?;
        if self.ranges.generation(range) != request.generation {
            return Err(ConnectError::aborted("the data range generation changed"));
        }
        match range
            .runtime
            .propose(KvCommand::FenceWrites { generation: request.generation })
            .await?
        {
            KvApplyResult::WritesFenced { index } => {
                Response::ok(FenceRangeWritesResponse { index, ..Default::default() })
            }
            _ => Err(ConnectError::internal("Raft fence command mismatch")),
        }
    }

    async fn digest(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, DigestRequest>,
    ) -> ServiceResult<DigestResponse> {
        let state = self.ranges.select(request.range_id)?.state.read().await;
        let at = state.readable(request.revision)?;
        let store = state.read_store();
        let pin = store.pin(at).map_err(storage_error)?;
        let applied = state.applied;
        drop(state);
        let mut hasher = Sha256::new();
        pin.visit(|exported| {
            let encoded = serde_json::to_vec(&exported)
                .map_err(|error| ConnectError::internal(format!("encoding a version: {error}")))?;
            hasher.update(encoded);
            Ok(())
        })
        .await?;
        Response::ok(DigestResponse {
            digest: encode_hex(&hasher.finalize()),
            applied,
            ..Default::default()
        })
    }
}

/// A replica may serve point requests as soon as it leads a data range.
fn require_metadata_voter(api: &KvApi, node: NodeId) -> Result<(), ConnectError> {
    if let Some(meta) = api.ranges.meta()
        && !meta.runtime.status().borrow().configuration.is_voter(node)
    {
        return Err(ConnectError::unavailable("the node must join the metadata range first"));
    }
    Ok(())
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
    transport: &PeerTransport,
    node: NodeId,
    raft_addr: &str,
    client_addr: &str,
) -> Result<(), ConnectError> {
    if raft_addr.is_empty() && client_addr.is_empty() {
        if transport.contains(node) {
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

/// Replace the member serving `member`'s slot with `member` (§4.3), on the leader: route it,
/// add it as a learner, wait until it holds everything committed, then swap it in as a voter.
async fn admit(
    runtime: &RaftRuntime,
    member: MemberId,
    raft_addr: SocketAddr,
    client_addr: SocketAddr,
) -> Result<LogIndex, ConnectError> {
    let status = runtime.status().borrow().clone();
    if status.role != "leader" {
        return Err(runtime.not_leader(status.leader));
    }
    if status.configuration.is_voter(member.node()) {
        return Ok(status.commit);
    }
    if !status.configuration.is_learner(member.node()) {
        let configuration = &status.configuration;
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
        let KvApplyResult::SetPeer = runtime.propose(route).await? else {
            return Err(ConnectError::internal("Raft peer command mismatch"));
        };
        runtime.change_membership(ConfigChange::AddLearner(member.node())).await?;
    }
    runtime.wait_until_caught_up(member.node()).await?;
    let configuration = runtime.status().borrow().configuration.clone();
    let other_slots = |id: &NodeId| MemberId::from(*id).slot() != member.slot();
    let voters = configuration.voters().filter(other_slots).chain([member.node()]).collect();
    let learners = configuration.learners().filter(other_slots).collect();
    runtime.set_members(voters, learners).await
}

/// A follower can reach leaders that joined after the restarting member last applied.
fn rejoin_leader_address(runtime: &RaftRuntime) -> Option<SocketAddr> {
    let progress = runtime.progress();
    let slot = Slot(u32::try_from(progress.leader_slot?).ok()?);
    if progress.is_leader || slot == runtime.member().slot() {
        return None;
    }
    runtime.client_address(slot).filter(|addr| *addr != runtime.config().client_addr)
}

/// Ask the node at `addr` to admit a rejoining member, as the member's own boot does.
pub(crate) async fn call_rejoin(
    addr: SocketAddr,
    request: RejoinRequest,
    admin_token: Option<&AdminToken>,
    tls: Option<&crate::TlsConfig>,
) -> Result<(), ConnectError> {
    send_rejoin(addr, request, admin_token.map(AdminToken::header), tls, true).await?;
    Ok(())
}

async fn send_rejoin(
    addr: SocketAddr,
    request: RejoinRequest,
    authorization: Option<HeaderValue>,
    tls: Option<&crate::TlsConfig>,
    follow: bool,
) -> Result<RejoinResponse, ConnectError> {
    let scheme = if tls.is_some() { "https" } else { "http" };
    let uri = format!("{scheme}://{addr}")
        .parse::<Uri>()
        .map_err(|_| ConnectError::invalid_argument(format!("{addr} is not a client address")))?;
    let mut config = ClientConfig::new(uri).with_default_timeout(REJOIN_CALL_TIMEOUT);
    if let Some(authorization) = authorization {
        config = config.with_default_header(AUTHORIZATION, authorization);
    }
    if follow {
        config = config.with_default_header(FOLLOW_REJOIN, "1");
    }
    let http = match tls {
        Some(tls) => HttpClient::with_tls(tls.node_client.clone()),
        None => HttpClient::plaintext(),
    };
    Ok(AdminServiceClient::new(http, config).rejoin(request).await?.into_owned())
}
