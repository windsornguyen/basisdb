//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A follower's refusal names the leader's client API as a typed detail.

use std::net::SocketAddr;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use basisdb_proto::generated::basisdb::kv::v1::NotLeader;
use buffa::Message as _;

use super::cluster::Cluster;
use super::versioned::ALL;
use super::{post_json, until, wait_for_cluster_leader};

/// Scenario: three nodes elect a leader, and a client registers a session on
/// a follower. Witness: the follower refuses with `failed_precondition` and a
/// `NotLeader` detail whose slot and `client_url` are the leader's own client
/// listener, and the same request sent once to that URL succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_refusal_names_the_leaders_client_api() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let (expected, message, not_leader) = refusal_from_current_leader(&cluster).await?;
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

/// A follower's refusal, taken again whenever leadership moved between finding the
/// leader and the follower's answer, so the refusal names the leader of that moment.
async fn refusal_from_current_leader(
    cluster: &Cluster,
) -> Result<(&crate::config::NodeConfig, String, NotLeader)> {
    for _ in 0..10 {
        let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
        let follower = (leader + 1) % ALL.len();
        let (message, not_leader) = refusal(cluster, follower).await?;
        let expected = &cluster.configs[leader];
        if not_leader.slot == u64::from(expected.slot.0) {
            return Ok((expected, message, not_leader));
        }
    }
    bail!("leadership kept moving")
}

/// The follower's refusal message and detail, once the follower has heard from the leader.
async fn refusal(cluster: &Cluster, follower: usize) -> Result<(String, NotLeader)> {
    let addr = cluster.configs[follower].client_addr;
    until(&[&cluster.runtimes[follower]], || async { Ok(refused(addr)?.is_some()) }).await?;
    refused(addr)?.context("the follower never named the leader")
}

/// The follower's refusal, or nothing while it cannot name the leader's client API yet.
fn refused(follower: SocketAddr) -> Result<Option<(String, NotLeader)>> {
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
    if not_leader.client_url.is_empty() {
        return Ok(None);
    }
    let message = error["message"].as_str().unwrap_or_default().to_owned();
    Ok(Some((message, not_leader)))
}
