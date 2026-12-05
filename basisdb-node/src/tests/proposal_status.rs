//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Integration tests for `ProposalPending` error details and `ProposalStatus`
//! resolution on real three-node clusters.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use basisdb_proto::generated::basisdb::kv::v1::{Compacted, NotLeader, ProposalPending};

use super::cluster::Cluster;
use super::versioned::ALL;
use super::{post_json, until, wait_for_cluster_leader};

const CLUSTERS: usize = 2;
const ITERATIONS_PER_CLUSTER: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolved {
    Committed,
    Superseded,
}

/// The invariant: when a leader appends a proposal and loses leadership before
/// applying it, the client receives `unavailable` with a `ProposalPending`
/// detail naming `(range_id, term, index)`, `ProposalStatus` resolves it to
/// `STATE_COMMITTED` or `STATE_SUPERSEDED`, and that verdict matches whether a
/// linearizable read observes the written value.
///
/// The witness runs 200 resolutions across 2 real three-node clusters, forcing
/// both committed (replicated before isolation) and superseded (unreplicated)
/// outcomes, and checks that both outcomes occur and every verdict agrees with
/// a linearizable `Range` read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_proposal_pending_resolves_to_match_linearizable_state() -> Result<()> {
    let mut handles = Vec::with_capacity(CLUSTERS);
    for cluster_id in 0..CLUSTERS {
        handles.push(tokio::spawn(run_cluster_iterations(cluster_id, ITERATIONS_PER_CLUSTER)));
    }
    let mut committed = 0usize;
    let mut superseded = 0usize;
    for handle in handles {
        let (c, s) = handle.await??;
        committed += c;
        superseded += s;
    }
    ensure!(
        committed + superseded == CLUSTERS * ITERATIONS_PER_CLUSTER,
        "expected {} resolved iterations, got committed={committed} superseded={superseded}",
        CLUSTERS * ITERATIONS_PER_CLUSTER
    );
    ensure!(committed > 0, "expected at least one COMMITTED outcome, got 0");
    ensure!(superseded > 0, "expected at least one SUPERSEDED outcome, got 0");
    #[expect(
        clippy::print_stderr,
        reason = "record committed and superseded counts across 200 iterations"
    )]
    {
        eprintln!(
            "proposal_pending_resolution: total={} committed={} superseded={}",
            committed + superseded,
            committed,
            superseded
        );
    }
    Ok(())
}

/// The invariant: `ProposalStatus` validates inputs, routes through the leader
/// (refusing followers with `NotLeader`), returns `STATE_PENDING` while the
/// commit index is below the queried index in the current term, answers
/// directly at the snapshot boundary, and returns a typed `Compacted`
/// (`out_of_range`) error whenever compaction makes the entry undecidable
/// rather than guessing.
///
/// The witness is a real three-node cluster with `snapshot_entries = 4` that
/// checks validation, pending-to-committed transition, leadership change to a
/// term >= 2, log compaction, exact snapshot boundary verdicts, and the typed
/// `Compacted` refusal below the snapshot boundary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_proposal_status_handles_pending_compacted_and_validation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 4).await?;
    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let leader_addr = cluster.configs[leader].client_addr;
    let follower = (leader + 1) % ALL.len();
    let follower_addr = cluster.configs[follower].client_addr;
    cluster.runtimes[leader].read_index().await?;

    // Validation: zero term or index is invalid_argument, unknown range is not_found.
    let (status, body) =
        post_json_async(leader_addr, "ProposalStatus", r#"{"rangeId":"1","term":"0","index":"1"}"#)
            .await?;
    assert_eq!(400, status, "{body}");
    assert!(body.contains("invalid_argument"), "{body}");

    let (status, body) =
        post_json_async(leader_addr, "ProposalStatus", r#"{"rangeId":"1","term":"1","index":"0"}"#)
            .await?;
    assert_eq!(400, status, "{body}");
    assert!(body.contains("invalid_argument"), "{body}");

    let (status, body) = post_json_async(
        leader_addr,
        "ProposalStatus",
        r#"{"rangeId":"99","term":"1","index":"1"}"#,
    )
    .await?;
    assert_eq!(404, status, "{body}");
    assert!(body.contains("not_found"), "{body}");

    // A follower refuses ProposalStatus with NotLeader.
    let (status, body) = post_json_async(
        follower_addr,
        "ProposalStatus",
        r#"{"rangeId":"1","term":"1","index":"1"}"#,
    )
    .await?;
    assert_eq!(400, status, "{body}");
    let err: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!("failed_precondition", err["code"]);
    let _: NotLeader = decode_detail(&err, "basisdb.kv.v1.NotLeader")?;

    // Querying commit + 1 in the current term returns STATE_PENDING, then transitions to COMMITTED.
    let status_snap = cluster.runtimes[leader].status().borrow().clone();
    let next_index = status_snap.commit + 1;
    let pending_body = serde_json::json!({
        "rangeId": "1",
        "term": status_snap.term.to_string(),
        "index": next_index.to_string(),
    })
    .to_string();
    let (code, body) = post_json_async(leader_addr, "ProposalStatus", &pending_body).await?;
    assert_eq!(200, code, "{body}");
    let parsed: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!("STATE_PENDING", parsed["state"], "{body}");

    let (code, body) = post_txn_async(leader_addr, "pending/probe", "committed").await?;
    assert_eq!(200, code, "{body}");
    let txn_resp: serde_json::Value = serde_json::from_str(&body)?;
    let rev: u64 = txn_resp["revision"].as_str().context("missing revision")?.parse()?;
    let committed_body = serde_json::json!({
        "rangeId": "1",
        "term": status_snap.term.to_string(),
        "index": rev.to_string(),
    })
    .to_string();
    let (code, body) = post_json_async(leader_addr, "ProposalStatus", &committed_body).await?;
    assert_eq!(200, code, "{body}");
    let parsed: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!("STATE_COMMITTED", parsed["state"], "{body}");

    // Force a leadership change so the new leader operates in term >= 2.
    cluster.apis[leader].ranges.transport().isolate(true, true);
    let survivors: Vec<usize> = ALL.into_iter().filter(|n| *n != leader).collect();
    let new_leader = wait_for_cluster_leader(&cluster.runtimes, &survivors).await?;
    cluster.apis[leader].ranges.transport().isolate(false, false);
    let new_leader_addr = cluster.configs[new_leader].client_addr;
    cluster.runtimes[new_leader].read_index().await?;

    // Write enough entries to trigger snapshot compaction on the term >= 2 leader.
    for i in 0..12 {
        let (code, body) =
            post_txn_async(new_leader_addr, &format!("compact/{i}"), &format!("v{i}")).await?;
        ensure!(code == 200, "compact write {i} failed: {code} {body}");
    }
    let leader_rt = &cluster.runtimes[new_leader];
    until(&[leader_rt], || async {
        let s = leader_rt.status().borrow().clone();
        Ok(s.snapshot_index >= 5 && s.snapshot_term >= 2)
    })
    .await?;

    let snap = leader_rt.status().borrow().clone();
    let (snap_idx, snap_term) = (snap.snapshot_index, snap.snapshot_term);
    assert!(snap_idx >= 5);
    assert!(snap_term >= 2);

    // Exact snapshot boundary: matching term is COMMITTED, mismatched terms are SUPERSEDED.
    assert_eq!(
        "STATE_COMMITTED",
        query_proposal_state(new_leader_addr, 1, snap_term, snap_idx).await?
    );
    assert_eq!(
        "STATE_SUPERSEDED",
        query_proposal_state(new_leader_addr, 1, snap_term - 1, snap_idx).await?
    );
    assert_eq!(
        "STATE_SUPERSEDED",
        query_proposal_state(new_leader_addr, 1, snap_term + 1, snap_idx).await?
    );

    // Below snapshot_index with term > snapshot_term is provably SUPERSEDED.
    assert_eq!(
        "STATE_SUPERSEDED",
        query_proposal_state(new_leader_addr, 1, snap_term + 1, 1).await?
    );

    // Below snapshot_index with term <= snapshot_term (and snapshot_term >= 2) is Compacted.
    let compacted_req = serde_json::json!({
        "rangeId": "1",
        "term": "1",
        "index": "1",
    })
    .to_string();
    let (code, body) = post_json_async(new_leader_addr, "ProposalStatus", &compacted_req).await?;
    assert_eq!(400, code, "{body}");
    let err: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!("out_of_range", err["code"], "{body}");
    let compacted: Compacted = decode_detail(&err, "basisdb.kv.v1.Compacted")?;
    assert_eq!(1, compacted.range_id);
    assert!(compacted.snapshot_index >= snap_idx);
    assert!(compacted.snapshot_term >= snap_term);

    Ok(())
}

async fn run_cluster_iterations(cluster_id: usize, target: usize) -> Result<(usize, usize)> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let mut committed = 0usize;
    let mut superseded = 0usize;
    let mut attempt = 0usize;

    while committed + superseded < target {
        let done = committed + superseded;
        attempt += 1;
        let mode = done % 5;
        let key = format!("pp/{cluster_id}/{done}/{attempt}");
        let value = format!("val-{cluster_id}-{done}-{attempt}");
        let Some(verdict) = run_one_iteration(&cluster, mode, &key, &value).await? else {
            // Leadership moved before the write reached the leader's log, so retry cleanly.
            continue;
        };
        match verdict {
            Resolved::Committed => committed += 1,
            Resolved::Superseded => superseded += 1,
        }
    }
    Ok((committed, superseded))
}

/// Force the leader to lose leadership between append and apply, decode
/// `ProposalPending`, resolve it via `ProposalStatus`, and assert that a
/// linearizable read agrees with the verdict. Returns `None` if leadership
/// changed before the write entered the log.
async fn run_one_iteration(
    cluster: &Cluster,
    mode: usize,
    key: &str,
    value: &str,
) -> Result<Option<Resolved>> {
    for node in ALL {
        cluster.apis[node].ranges.transport().isolate(false, false);
    }
    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    if cluster.runtimes[leader].read_index().await.is_err() {
        return Ok(None);
    }
    let survivors: Vec<usize> = ALL.into_iter().filter(|n| *n != leader).collect();
    let before_last = cluster.runtimes[leader].status().borrow().last_index;
    // Let followers catch up to before_last so any entry past it is our write.
    let watched: Vec<&crate::runtime::RaftRuntime> =
        ALL.iter().map(|n| cluster.runtimes[*n].as_ref()).collect();
    until(&watched, || async {
        let still_leading = cluster.runtimes[leader].mode() == "leader";
        let caught_up = survivors
            .iter()
            .all(|n| cluster.runtimes[*n].status().borrow().last_index >= before_last);
        Ok(!still_leading || caught_up)
    })
    .await?;
    if cluster.runtimes[leader].mode() != "leader" {
        return Ok(None);
    }

    let leader_addr = cluster.configs[leader].client_addr;
    let (status, body) = match mode {
        // Symmetric partition before append: followers never receive the entry -> SUPERSEDED.
        0 | 2 => {
            cluster.apis[leader].ranges.transport().isolate(true, true);
            post_txn_async(leader_addr, key, value).await?
        }
        // Drop inbound first so AppendRequest reaches both followers while AppendResponse is
        // dropped, then cut outbound once followers append so the leader steps down.
        1 | 3 => {
            cluster.apis[leader].ranges.transport().isolate(true, false);
            let k = key.to_owned();
            let v = value.to_owned();
            let write = tokio::spawn(async move { post_txn_async(leader_addr, &k, &v).await });
            until(&watched, || async {
                let still_leading = cluster.runtimes[leader].mode() == "leader";
                let replicated = survivors
                    .iter()
                    .all(|n| cluster.runtimes[*n].status().borrow().last_index > before_last);
                Ok(!still_leading || replicated)
            })
            .await?;
            cluster.apis[leader].ranges.transport().isolate(true, true);
            write.await??
        }
        // Timed race: drop inbound, pause briefly, then cut outbound too.
        _ => {
            cluster.apis[leader].ranges.transport().isolate(true, false);
            let k = key.to_owned();
            let v = value.to_owned();
            let write = tokio::spawn(async move { post_txn_async(leader_addr, &k, &v).await });
            tokio::time::sleep(Duration::from_millis(2)).await;
            cluster.apis[leader].ranges.transport().isolate(true, true);
            write.await??
        }
    };

    if status == 400 {
        let err: serde_json::Value = serde_json::from_str(&body).context(body.clone())?;
        if err["code"] == "failed_precondition" {
            return Ok(None);
        }
    }
    ensure!(
        status == 503,
        "expected 503 ProposalPending from isolated leader (mode={mode}), got {status}: {body}"
    );
    let err: serde_json::Value = serde_json::from_str(&body).context(body.clone())?;
    ensure!(err["code"] == "unavailable", "expected unavailable, got {body}");
    let pending: ProposalPending = decode_detail(&err, "basisdb.kv.v1.ProposalPending")?;
    ensure!(pending.range_id == 1, "unexpected range_id in {pending:?}");
    ensure!(pending.term >= 1 && pending.index >= 1, "invalid position in {pending:?}");

    // Resolve on the surviving quorum while the deposed leader is still isolated.
    let verdict = resolve_on_survivors(cluster, &survivors, &pending).await?;
    let observed = linearizable_read_on_survivors(cluster, &survivors, key).await?;
    match verdict {
        Resolved::Committed => ensure!(
            observed.as_deref() == Some(value.as_bytes()),
            "ProposalStatus reported COMMITTED for ({}, {}) but linearizable read returned {:?}",
            pending.term,
            pending.index,
            observed.as_deref().map(String::from_utf8_lossy)
        ),
        Resolved::Superseded => ensure!(
            observed.is_none(),
            "ProposalStatus reported SUPERSEDED for ({}, {}) but linearizable read observed {:?}",
            pending.term,
            pending.index,
            observed.as_deref().map(String::from_utf8_lossy)
        ),
    }

    cluster.apis[leader].ranges.transport().isolate(false, false);
    Ok(Some(verdict))
}

async fn resolve_on_survivors(
    cluster: &Cluster,
    survivors: &[usize],
    pending: &ProposalPending,
) -> Result<Resolved> {
    let request = serde_json::json!({
        "rangeId": pending.range_id.to_string(),
        "term": pending.term.to_string(),
        "index": pending.index.to_string(),
    })
    .to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        ensure!(
            tokio::time::Instant::now() < deadline,
            "ProposalStatus did not settle for {pending:?}"
        );
        let new_leader = wait_for_cluster_leader(&cluster.runtimes, survivors).await?;
        let addr = cluster.configs[new_leader].client_addr;
        let (status, body) = post_json_async(addr, "ProposalStatus", &request).await?;
        if status == 200 {
            let parsed: serde_json::Value = serde_json::from_str(&body).context(body.clone())?;
            match parsed["state"].as_str() {
                Some("STATE_COMMITTED") => return Ok(Resolved::Committed),
                Some("STATE_SUPERSEDED") => return Ok(Resolved::Superseded),
                Some("STATE_PENDING") => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
                other => bail!("unexpected ProposalStatus state {other:?} in {body}"),
            }
        }
        let err: serde_json::Value = serde_json::from_str(&body).context(body.clone())?;
        if matches!(err["code"].as_str(), Some("failed_precondition" | "unavailable")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        }
        bail!("ProposalStatus failed unexpectedly: {status} {body}");
    }
}

async fn linearizable_read_on_survivors(
    cluster: &Cluster,
    survivors: &[usize],
    key: &str,
) -> Result<Option<Vec<u8>>> {
    let request = serde_json::json!({
        "key": STANDARD.encode(key.as_bytes()),
    })
    .to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        ensure!(tokio::time::Instant::now() < deadline, "linearizable read timed out for {key}");
        let new_leader = wait_for_cluster_leader(&cluster.runtimes, survivors).await?;
        let addr = cluster.configs[new_leader].client_addr;
        let (status, body) = post_json_async(addr, "Range", &request).await?;
        if status == 200 {
            let parsed: serde_json::Value = serde_json::from_str(&body).context(body.clone())?;
            let kvs = parsed["kvs"].as_array().map_or(&[][..], Vec::as_slice);
            if kvs.is_empty() {
                return Ok(None);
            }
            let encoded = kvs[0]["value"].as_str().unwrap_or_default();
            return Ok(Some(STANDARD.decode(encoded)?));
        }
        let err: serde_json::Value = serde_json::from_str(&body).context(body.clone())?;
        if matches!(err["code"].as_str(), Some("failed_precondition" | "unavailable")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        }
        bail!("Range read failed unexpectedly: {status} {body}");
    }
}

async fn query_proposal_state(
    addr: SocketAddr,
    range_id: u64,
    term: u64,
    index: u64,
) -> Result<String> {
    let body = serde_json::json!({
        "rangeId": range_id.to_string(),
        "term": term.to_string(),
        "index": index.to_string(),
    })
    .to_string();
    let (status, response) = post_json_async(addr, "ProposalStatus", &body).await?;
    ensure!(status == 200, "ProposalStatus returned {status}: {response}");
    let parsed: serde_json::Value = serde_json::from_str(&response).context(response.clone())?;
    parsed["state"].as_str().map(str::to_owned).context("missing state field")
}

async fn post_txn_async(addr: SocketAddr, key: &str, value: &str) -> Result<(u16, String)> {
    let body = serde_json::json!({
        "success": [{
            "requestPut": {
                "key": STANDARD.encode(key.as_bytes()),
                "value": STANDARD.encode(value.as_bytes()),
            }
        }]
    })
    .to_string();
    post_json_async(addr, "Txn", &body).await
}

async fn post_json_async(
    addr: SocketAddr,
    method: &'static str,
    body: &str,
) -> Result<(u16, String)> {
    let body = body.to_owned();
    tokio::task::spawn_blocking(move || post_json(addr, method, &body)).await?
}

fn decode_detail<M: buffa::Message>(error: &serde_json::Value, type_name: &str) -> Result<M> {
    let detail = error["details"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|detail| detail["type"] == type_name)
        .with_context(|| format!("error carries no {type_name} detail: {error}"))?;
    let value = detail["value"].as_str().unwrap_or_default().trim_end_matches('=');
    let bytes = STANDARD_NO_PAD.decode(value)?;
    Ok(M::decode_from_slice(&bytes)?)
}
