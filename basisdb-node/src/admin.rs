//! Membership administration for the Raft group.

use basisdb_proto::generated::basisdb::admin::v1::{
    AdminService, ChangeMembershipRequest, ChangeMembershipResponse, MembershipChange,
    MembershipRequest, MembershipResponse,
};
use basisdb_raft::{ConfigChange, NodeId};
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};

use crate::service::KvApi;

#[allow(refining_impl_trait)]
impl AdminService for KvApi {
    async fn membership(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, MembershipRequest>,
    ) -> ServiceResult<MembershipResponse> {
        let configuration = self.runtime.configuration().await;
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
        // The transport only knows the configured peers, so a change may only
        // name one of them.
        let node = NodeId(request.node_id);
        if !self.config.peers.contains_key(&node) {
            return Err(ConnectError::invalid_argument("unknown node"));
        }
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
        let index = self.runtime.change_membership(change).await?;
        Response::ok(ChangeMembershipResponse { index, ..Default::default() })
    }
}
