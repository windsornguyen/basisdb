//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Txn, Range and Compact on three nodes, through the calls the RPCs make.

use std::ops::Bound;
use std::time::Duration;

use anyhow::{Result, bail};
use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::compare::TargetUnion;
use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::op_result::Response;
use basisdb_proto::generated::basisdb::kv::v1::{
    CompactRequest, Compare, DeleteRangeOp, Op, PutOp, PutRequest, RangeRequest, RangeResponse,
    TxnRequest, TxnResponse, compare,
};
use connectrpc::{ConnectError, ErrorCode};

use super::cluster::Cluster;
use super::{not_leader, outcome_unknown, wait_for_cluster_leader};
use crate::command::{KvApplyResult, KvCommand};
use crate::config::StoreConfig;
use crate::txn::{MAX_TXN_BYTES, MAX_TXN_OPS};

pub(super) const ALL: [usize; 3] = [0, 1, 2];

pub(super) fn put(key: &[u8], value: &[u8]) -> Op {
    let put = PutOp { key: key.to_vec(), value: value.to_vec(), ..Default::default() };
    Op { request: put.into(), ..Default::default() }
}

pub(super) fn range(key: &[u8], range_end: &[u8], revision: u64) -> RangeRequest {
    RangeRequest {
        key: key.to_vec(),
        range_end: range_end.to_vec(),
        revision,
        ..Default::default()
    }
}

/// Holds while `key` was last written at `revision`, or is absent and `revision` is 0.
pub(super) fn mod_is(key: &[u8], revision: u64) -> Compare {
    Compare {
        result: compare::Result::RESULT_EQUAL.into(),
        target: compare::Target::TARGET_MOD.into(),
        key: key.to_vec(),
        target_union: Some(TargetUnion::ModRevision(revision)),
        ..Default::default()
    }
}

/// Flume's append: write record `seq` and move the head to it, only if the
/// head is still the one written at `head`. Otherwise read the head.
pub(super) fn append(seq: u64, head: u64) -> TxnRequest {
    let record = format!("s/r/{seq:08}");
    TxnRequest {
        compare: vec![mod_is(b"s/head", head)],
        success: vec![put(b"s/head", seq.to_string().as_bytes()), put(record.as_bytes(), b"event")],
        failure: vec![Op { request: range(b"s/head", b"", 0).into(), ..Default::default() }],
        ..Default::default()
    }
}

/// Run `call` on the leader among `nodes`, again while the leader moves,
/// and return the call's own result.
pub(super) async fn on_leader<T, F, Fut>(
    cluster: &Cluster,
    nodes: &[usize],
    call: F,
) -> Result<Result<T, ConnectError>>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = Result<T, ConnectError>>,
{
    for _ in 0..20 {
        let leader = wait_for_cluster_leader(&cluster.runtimes, nodes).await?;
        match call(leader).await {
            Err(error) if error.message.as_deref().is_some_and(leader_moved) => {}
            result => return Ok(result),
        }
    }
    bail!("the leader kept moving")
}

fn leader_moved(message: &str) -> bool {
    message.starts_with("not leader") || message == "leadership changed; retry"
}

pub(super) async fn txn(
    cluster: &Cluster,
    nodes: &[usize],
    request: TxnRequest,
) -> Result<TxnResponse> {
    Ok(on_leader(cluster, nodes, |node| cluster.apis[node].txn_apply(request.clone())).await??)
}

/// Append records `seqs` in order and return the revision of each.
pub(super) async fn append_all(
    cluster: &Cluster,
    nodes: &[usize],
    seqs: std::ops::RangeInclusive<u64>,
    mut head: u64,
) -> Result<Vec<u64>> {
    let mut revisions = Vec::new();
    for seq in seqs {
        head = append_once(cluster, nodes, seq, head).await?;
        revisions.push(head);
    }
    Ok(revisions)
}

/// Append record `seq` on `head` as a Flume client does, and return its
/// revision. After an attempt whose outcome is unknown, the next attempt's
/// failure branch re-reads the head: a head that names `seq` means the
/// unknown attempt committed, and any other head is appended on again. A head
/// that moved with no unknown attempt is an error.
async fn append_once(cluster: &Cluster, nodes: &[usize], seq: u64, mut head: u64) -> Result<u64> {
    let mut unknown = false;
    for _ in 0..20 {
        let leader = wait_for_cluster_leader(&cluster.runtimes, nodes).await?;
        let response = match cluster.apis[leader].txn_apply(append(seq, head)).await {
            Ok(response) => response,
            Err(error) if not_leader(&error) => continue,
            Err(error) if outcome_unknown(&error) => {
                unknown = true;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if response.succeeded {
            return Ok(response.revision);
        }
        if !unknown {
            bail!("append {seq} found the head moved from {head}");
        }
        let Some(Response::ResponseRange(read)) = &response.responses[0].response else {
            bail!("the failure branch of append {seq} returned {:?}", response.responses);
        };
        let Some(current) = read.kvs.first() else {
            bail!("append {seq} found no head after the head moved from {head}");
        };
        if current.value == seq.to_string().as_bytes() {
            return Ok(current.mod_revision);
        }
        head = current.mod_revision;
    }
    bail!("append {seq} found no stable leader")
}

/// Wait up to five seconds for `check` to hold.
pub(super) async fn wait_until<F, Fut>(check: F) -> Result<()>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<bool>>,
{
    for _ in 0..500 {
        if check().await? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("the condition did not hold within five seconds")
}

fn values(response: &RangeResponse) -> Vec<(&[u8], &[u8])> {
    response.kvs.iter().map(|kv| (kv.key.as_slice(), kv.value.as_slice())).collect()
}

fn assert_refused<T: std::fmt::Debug>(
    result: Result<T, ConnectError>,
    code: ErrorCode,
    text: &str,
) {
    let error = result.expect_err("the call is refused");
    assert_eq!(code, error.code, "{error:?}");
    assert!(error.message.as_deref().is_some_and(|m| m.contains(text)), "{error:?} lacks {text}");
}

/// The invariant: an append commits only on the head it read, and a range
/// reads one revision, linearizably at 0 and as of then at a past one,
/// until compaction passes it. The witness is a stale append taking the
/// failure branch, ranges at the latest and a past revision, and the same
/// past range refused with the watermark after a compact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_append_commits_on_the_head_it_read() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let revisions = append_all(&cluster, &ALL, 1..=2, 0).await?;
    let stale = txn(&cluster, &ALL, append(3, revisions[0])).await?;
    assert!(!stale.succeeded);
    let Some(Response::ResponseRange(head)) = &stale.responses[0].response else {
        bail!("the failure branch returned {:?}", stale.responses);
    };
    assert_eq!(revisions[1], head.kvs[0].mod_revision, "the failure branch read the head");

    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let api = &cluster.apis[leader];
    let latest = api.range_at(range(b"s/", b"s0", 0)).await?;
    assert_eq!(
        vec![(&b"s/head"[..], &b"2"[..]), (b"s/r/00000001", b"event"), (b"s/r/00000002", b"event")],
        values(&latest)
    );
    assert_eq!(stale.revision, latest.revision, "the stale append still took a revision");
    let past = api.range_at(range(b"s/", b"s0", revisions[0])).await?;
    assert_eq!(vec![(&b"s/head"[..], &b"1"[..]), (b"s/r/00000001", b"event")], values(&past));
    let page =
        api.range_at(RangeRequest { limit: 1, keys_only: true, ..range(b"s/", b"\0", 0) }).await?;
    assert_eq!(
        (1, true, 3, &b""[..]),
        (page.kvs.len(), page.more, page.count, page.kvs[0].value.as_slice())
    );
    let counted =
        api.range_at(RangeRequest { count_only: true, ..range(b"s/r/", b"s/r0", 0) }).await?;
    assert_eq!((0, 2), (counted.kvs.len(), counted.count));
    assert_refused(
        api.range_at(range(b"s/", b"s0", 1 << 40)).await,
        ErrorCode::OutOfRange,
        "is ahead of applied",
    );
    let follower = (0..3).find(|node| *node != leader).unwrap_or_default();
    let refused = cluster.apis[follower].range_at(range(b"s/", b"s0", 0)).await;
    assert_refused(refused, ErrorCode::FailedPrecondition, "not leader");
    // A quorum without this follower may have committed the revision it is about to serve.
    wait_until(|| async { Ok(cluster.states[follower].read().await.applied >= revisions[0]) })
        .await?;
    let at_follower = cluster.apis[follower].range_at(range(b"s/", b"s0", revisions[0])).await?;
    assert_eq!(values(&past), values(&at_follower), "a follower serves a past revision");

    let compacted = on_leader(&cluster, &ALL, |node| {
        cluster.apis[node]
            .compact_below(CompactRequest { revision: revisions[1], ..Default::default() })
    })
    .await??;
    assert_eq!(revisions[1], compacted.revision);
    let below = on_leader(&cluster, &ALL, |node| {
        cluster.apis[node].range_at(range(b"s/", b"s0", revisions[0]))
    })
    .await?;
    assert_refused(below, ErrorCode::OutOfRange, &format!("watermark is {}", revisions[1]));
    let at_watermark = api.range_at(range(b"s/", b"s0", revisions[1])).await?;
    assert_eq!(
        values(&latest),
        values(&at_watermark),
        "the newest version below the watermark stays"
    );
    Ok(())
}

/// The invariant: a transaction retried with its session's sequence applies
/// once and returns its first result, and reusing the sequence for another
/// transaction is refused. The witness is the same revision twice, one
/// record in the stream, and an aborted third request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_retried_txn_applies_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let register = |node: usize| cluster.runtimes[node].propose(KvCommand::RegisterSession);
    let KvApplyResult::RegisterSession(session) = on_leader(&cluster, &ALL, register).await??
    else {
        bail!("session proposal returned the wrong result");
    };
    let client_id = session.client_id;
    let first = TxnRequest { client_id, sequence: 1, ..append(1, 0) };
    let applied = txn(&cluster, &ALL, first.clone()).await?;
    let retried = txn(&cluster, &ALL, first).await?;
    assert!(applied.succeeded);
    assert_eq!(applied, retried);
    let records = on_leader(&cluster, &ALL, |node| {
        cluster.apis[node].range_at(RangeRequest { count_only: true, ..range(b"s/r/", b"s/r0", 0) })
    })
    .await??;
    assert_eq!(1, records.count);
    let reused = TxnRequest { client_id, sequence: 1, ..append(2, applied.revision) };
    let result =
        on_leader(&cluster, &ALL, |node| cluster.apis[node].txn_apply(reused.clone())).await?;
    assert_refused(result, ErrorCode::Aborted, "sequence reused for different request");
    let next = TxnRequest { client_id, sequence: 2, ..append(2, applied.revision) };
    assert!(txn(&cluster, &ALL, next).await?.succeeded);
    Ok(())
}

/// The invariant: taking a snapshot never stalls the leader long enough to
/// lose its leadership. The witness is 200 appends sent straight to the first
/// leader of a cluster that snapshots every 8 entries, each committed by it,
/// and that node still leading after the last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_snapshots_keep_the_leader() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8).await?;
    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let mut head = 0;
    for seq in 1..=200 {
        let response = cluster.apis[leader].txn_apply(append(seq, head)).await?;
        assert!(response.succeeded, "append {seq} found the head moved from {head}");
        head = response.revision;
    }
    assert_eq!("leader", cluster.runtimes[leader].mode().await);
    Ok(())
}

/// The invariant: a transaction at each limit commits on every replica, so
/// it fits one Raft message, and one past it is refused before it is
/// proposed. The witness is 1,024 ops and then 256 KiB of 0xFF values,
/// which JSON spends the most bytes on, read back from every node, and
/// 1,024 compares that fit both limits but not a message, refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_txn_limits_admit_what_fits_one_message() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let ops: Vec<Op> =
        (0..MAX_TXN_OPS).map(|i| put(format!("ops/{i:04}").as_bytes(), b"x")).collect();
    let full =
        txn(&cluster, &ALL, TxnRequest { success: ops.clone(), ..Default::default() }).await?;
    let over =
        TxnRequest { success: ops, failure: vec![put(b"ops/x", b"x")], ..Default::default() };
    let result =
        on_leader(&cluster, &ALL, |node| cluster.apis[node].txn_apply(over.clone())).await?;
    assert_refused(result, ErrorCode::InvalidArgument, "1025 ops; the limit is 1024");

    let keys = ["big/0", "big/1", "big/2", "big/3", "big/4"];
    let value_bytes = MAX_TXN_BYTES - keys.iter().map(|key| key.len()).sum::<usize>();
    let values: Vec<Vec<u8>> = (0..keys.len())
        .map(|i| {
            vec![u8::MAX; value_bytes / keys.len() + usize::from(i < value_bytes % keys.len())]
        })
        .collect();
    let big: Vec<Op> =
        keys.iter().zip(&values).map(|(key, value)| put(key.as_bytes(), value)).collect();
    let heavy =
        txn(&cluster, &ALL, TxnRequest { success: big.clone(), ..Default::default() }).await?;
    let mut past = big;
    past[0] = put(b"big/0", &[values[0].clone(), vec![0]].concat());
    let past = TxnRequest { success: past, ..Default::default() };
    let result =
        on_leader(&cluster, &ALL, |node| cluster.apis[node].txn_apply(past.clone())).await?;
    assert_refused(
        result,
        ErrorCode::InvalidArgument,
        "262145 bytes of keys and values; the limit is 262144",
    );
    // Single-key compares carry their key twice, so these fit the limits
    // but not a message, and must be refused rather than stall the log.
    let wide: Vec<Compare> = (0..MAX_TXN_OPS)
        .map(|i| mod_is(&[vec![u8::MAX; 254], i.to_be_bytes()[6..].to_vec()].concat(), 0))
        .collect();
    let wide = TxnRequest { compare: wide, ..Default::default() };
    let result =
        on_leader(&cluster, &ALL, |node| cluster.apis[node].txn_apply(wide.clone())).await?;
    assert_refused(result, ErrorCode::InvalidArgument, "log entry, over the limit");

    for node in ALL {
        wait_until(|| async {
            let state = cluster.states[node].read().await;
            Ok(state.store.applied() >= heavy.revision)
        })
        .await?;
        let state = cluster.states[node].read().await;
        let keys = (Bound::Included(b"ops/".to_vec()), Bound::Excluded(b"ops0".to_vec()));
        let ops = state.store.scan(&keys, full.revision, usize::MAX)?;
        assert_eq!(MAX_TXN_OPS, ops.kvs.len(), "node {node} holds every op");
        let read = state.store.get(b"big/4", heavy.revision)?.map(|kv| kv.record.value);
        assert_eq!(Some(basisdb_mvcc::Value::Bytes(values[4].clone())), read, "node {node}");
    }
    Ok(())
}

/// The invariant: past `max_store_bytes` the leader refuses puts from Txn
/// and v1 alike, yet admits the delete and compaction that free the space.
/// The witness is a refused put, an admitted delete and compact, the store
/// back to zero bytes, and the refused put admitted again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_full_store_refuses_puts_and_admits_deletes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = StoreConfig { max_bytes: 8192, ..StoreConfig::default() };
    let cluster = Cluster::start_with(dir.path(), 8192, store, &[]).await?;
    let filler = TxnRequest { success: vec![put(b"full/a", &[1; 6000])], ..Default::default() };
    txn(&cluster, &ALL, filler).await?;
    let more = TxnRequest { success: vec![put(b"full/b", &[2; 4000])], ..Default::default() };
    let refused =
        on_leader(&cluster, &ALL, |node| cluster.apis[node].txn_apply(more.clone())).await?;
    assert_refused(refused, ErrorCode::ResourceExhausted, "database is full: 6006 of 8192 bytes");
    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let client_id = super::registered_session(&cluster.runtimes[leader]).await?;
    let v1 = PutRequest {
        client_id,
        sequence: 1,
        namespace: "full".into(),
        key: "b".into(),
        body: vec![2; 4000],
        ..Default::default()
    };
    let refused =
        super::post_json(cluster.configs[leader].client_addr, "Put", &serde_json::to_string(&v1)?)?;
    assert_eq!(429, refused.0, "{}", refused.1);
    assert!(refused.1.contains("database is full"), "{}", refused.1);

    let delete = DeleteRangeOp {
        key: b"full/".to_vec(),
        range_end: b"full0".to_vec(),
        ..Default::default()
    };
    let delete = TxnRequest {
        success: vec![Op { request: delete.into(), ..Default::default() }],
        ..Default::default()
    };
    let deleted = txn(&cluster, &ALL, delete).await?;
    let compacted = on_leader(&cluster, &ALL, |node| {
        cluster.apis[node]
            .compact_below(CompactRequest { revision: deleted.revision, ..Default::default() })
    })
    .await??;
    assert_eq!(deleted.revision, compacted.revision);
    for node in ALL {
        let bytes = || async { Ok(cluster.states[node].read().await.store.bytes() == 0) };
        wait_until(bytes).await?;
    }
    let more = TxnRequest { success: vec![put(b"full/b", &[2; 4000])], ..Default::default() };
    assert!(txn(&cluster, &ALL, more).await?.succeeded);
    Ok(())
}
