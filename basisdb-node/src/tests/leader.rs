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
use super::{WAIT_LIMIT, post_json, wait_on_runtimes};

/// Scenario: three nodes elect a leader, and a client registers a session on
/// a follower. Witness: the follower refuses with `failed_precondition` and a
/// `NotLeader` detail whose slot and `client_url` are the leader's own client
/// listener, and the same request sent once to that URL succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_refusal_names_the_leaders_client_api() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let deadline = tokio::time::Instant::now() + WAIT_LIMIT;
    loop {
        let (leader, follower) = wait_for_leader_and_follower(&cluster).await?;
        let expected = &cluster.configs[leader];
        let follower_addr = cluster.configs[follower].client_addr;
        let Some((message, not_leader)) = refusal(follower_addr, expected.slot.0).await? else {
            if tokio::time::Instant::now() < deadline {
                continue;
            }
            bail!("leadership kept moving before a follower refused with the current leader");
        };
        let url = format!("http://{}", expected.client_addr);
        assert_eq!(u64::from(expected.slot.0), not_leader.slot);
        assert_eq!(url, not_leader.client_url);
        assert_eq!(
            format!("not leader of range 1; the leader is node {} at {url}", expected.slot),
            message
        );

        let followed: SocketAddr = not_leader.client_url.trim_start_matches("http://").parse()?;
        let (status, body) =
            tokio::task::spawn_blocking(move || post_json(followed, "RegisterSession", "{}"))
                .await??;
        if status == 200 {
            return Ok(());
        }
        let moved = status == 503
            || (status == 400
                && (body.contains("not leader") || body.contains("leadership changed")));
        if moved && tokio::time::Instant::now() < deadline {
            continue;
        }
        bail!("request to the leader's client URL failed: {status} {body}");
    }
}

/// Wait on runtime progress until one node leads and a follower knows its slot.
async fn wait_for_leader_and_follower(cluster: &Cluster) -> Result<(usize, usize)> {
    wait_on_runtimes(
        &cluster.runtimes,
        &ALL,
        "cluster never settled on a leader known to a follower",
        || async {
            let mut leader = None;
            for node in ALL {
                if cluster.runtimes[node].mode().await == "leader" && leader.replace(node).is_some()
                {
                    leader = None;
                    break;
                }
            }
            let Some(leader) = leader else {
                return Ok(None);
            };
            let leader_slot = u64::from(cluster.configs[leader].slot.0);
            for node in ALL.into_iter().filter(|&node| node != leader) {
                let progress = cluster.runtimes[node].progress().await;
                if !progress.is_leader && progress.leader_slot == Some(leader_slot) {
                    return Ok(Some((leader, node)));
                }
            }
            Ok(None)
        },
    )
    .await
}

/// Ask `follower` to register a session and return its refusal if it still
/// follows `expected_slot`, or `None` when leadership shifted in flight.
async fn refusal(follower: SocketAddr, expected_slot: u32) -> Result<Option<(String, NotLeader)>> {
    let (status, body) =
        tokio::task::spawn_blocking(move || post_json(follower, "RegisterSession", "{}")).await??;
    if status == 200 || status == 503 {
        return Ok(None);
    }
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
    if not_leader.client_url.is_empty() || not_leader.slot != u64::from(expected_slot) {
        return Ok(None);
    }
    let message = error["message"].as_str().unwrap_or_default().to_owned();
    Ok(Some((message, not_leader)))
}
