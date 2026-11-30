//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A follower's refusal names the leader's client API as a typed detail.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use basisdb_proto::generated::basisdb::kv::v1::NotLeader;
use buffa::Message as _;

use super::cluster::Cluster;
use super::versioned::ALL;
use super::{post_json, wait_for_cluster_leader};

/// Scenario: three nodes elect a leader, and a client registers a session on
/// a follower. Witness: the follower refuses with `failed_precondition` and a
/// `NotLeader` detail whose slot and `client_url` are the leader's own client
/// listener, and the same request sent once to that URL succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_refusal_names_the_leaders_client_api() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let follower = cluster.configs[(leader + 1) % ALL.len()].client_addr;
    let expected = &cluster.configs[leader];

    let (message, not_leader) = refusal(follower).await?;
    let url = format!("http://{}", expected.client_addr);
    assert_eq!(u64::from(expected.slot.0), not_leader.slot);
    assert_eq!(url, not_leader.client_url);
    assert_eq!(
        format!("not leader of range 1; the leader is node {} at {url}", expected.slot),
        message
    );

    let followed: SocketAddr = not_leader.client_url.trim_start_matches("http://").parse()?;
    let (status, body) = post_json(followed, "RegisterSession", "{}")?;
    assert_eq!(200, status, "{body}");
    Ok(())
}

/// The follower's refusal message and detail, once the follower has heard from the leader.
async fn refusal(follower: SocketAddr) -> Result<(String, NotLeader)> {
    for _ in 0..200 {
        let (status, body) = post_json(follower, "RegisterSession", "{}")?;
        let error: serde_json::Value = serde_json::from_str(&body).context(body.clone())?;
        if status != 400 || error["code"] != "failed_precondition" {
            bail!("the follower did not refuse as not leader: {status} {body}");
        }
        let detail = error["details"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|detail| detail["type"] == "basisdb.kv.v1.NotLeader")
            .with_context(|| format!("the refusal has no NotLeader detail: {body}"))?;
        let value = detail["value"].as_str().unwrap_or_default();
        let not_leader = NotLeader::decode_from_slice(&STANDARD_NO_PAD.decode(value)?)?;
        if !not_leader.client_url.is_empty() {
            let message = error["message"].as_str().unwrap_or_default().to_owned();
            return Ok((message, not_leader));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("the follower never named the leader")
}
