//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Peer streams and late-node snapshots work with certificate verification enabled.

use anyhow::Result;
use basisdb_proto::generated::basisdb::admin::v1::RejoinRequest;
use basisdb_proto::generated::basisdb::kv::v1::{KvServiceClient, StatusRequest};
use connectrpc::ErrorCode;
use connectrpc::client::{ClientConfig, HttpClient};

use super::cluster::Cluster;
use super::{put_command, until};
use crate::command::{KvApplyResult, KvCommand};
use crate::tls::tests::Certificates;
use crate::v1::KvName;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn install_a_late_snapshot_over_mutual_tls() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let certs = Certificates::new()?;
    let mut cluster = Cluster::start_tls(dir.path(), certs.node.clone(), &[2]).await?;
    let group = cluster.group(&[0, 1]);
    let KvApplyResult::RegisterSession(session) = group.propose(KvCommand::RegisterSession).await?
    else {
        anyhow::bail!("unexpected session result");
    };
    for sequence in 1..=40 {
        group.propose(put_command(session.client_id, sequence, false)).await?;
    }
    cluster.launch(2)?;
    until(&[&cluster.runtimes[2]], || async {
        let state = cluster.states[2].read().await.clone();
        Ok(state.snapshots_installed > 0
            && state.record(&KvName::new("test", "key")?).await?.is_some())
    })
    .await?;
    let client = KvServiceClient::new(
        HttpClient::with_tls(certs.node.node_client.clone()),
        ClientConfig::new(format!("https://{}", cluster.configs[2].client_addr).parse()?),
    );
    client.status(StatusRequest::default()).await?;
    // A handler refusal proves the boot-time administrative client completed mTLS.
    let refused = crate::admin::call_rejoin(
        cluster.configs[2].client_addr,
        RejoinRequest::default(),
        None,
        Some(&certs.node),
    )
    .await
    .expect_err("the default request has no valid member incarnation");
    assert_eq!(refused.code, ErrorCode::InvalidArgument);
    let error = cluster.runtimes[2].not_leader(Some(cluster.runtimes[0].member().node()));
    assert!(error.to_string().contains("https://"));
    Ok(())
}
