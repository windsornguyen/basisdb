//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use anyhow::Result;
use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::op_result::Response;
use basisdb_proto::generated::basisdb::kv::v1::{
    AtomicOp, KeyRef, Op, PutOp, TxnRequest, TxnResponse, atomic_op,
};

use super::cluster::Cluster;
use super::versioned::{ALL, mod_is, put, range, txn};
use crate::command::{KvApplyResult, KvCommand};
use crate::txn::admit;

const HEAD: &[u8] = b"stream/head";
const PREFIX: &[u8] = b"stream/records/";
const END: &[u8] = b"stream/records0";
const BATCH: u16 = 256;

fn add(delta: u64) -> Op {
    let atomic = AtomicOp {
        key: HEAD.to_vec(),
        mutation: atomic_op::Mutation::MUTATION_ADD_U64_CHECKED.into(),
        param: delta.to_le_bytes().to_vec(),
        ..Default::default()
    };
    Op { request: atomic.into(), ..Default::default() }
}

fn record(source: u32, offset: i64, value: u8, prev_kv: bool) -> Op {
    let put = PutOp {
        key_ref: KeyRef { prefix: PREFIX.to_vec(), op: source, offset, ..Default::default() }
            .into(),
        value: vec![value],
        prev_kv,
        ..Default::default()
    };
    Op { request: put.into(), ..Default::default() }
}

fn batch(writer: u8) -> Vec<Op> {
    std::iter::once(add(u64::from(BATCH)))
        .chain((-255..=0).map(|offset| record(0, offset, writer, false)))
        .collect()
}

fn counter(response: &TxnResponse) -> Option<u64> {
    match &response.responses.first()?.response {
        Some(Response::ResponseAtomic(result)) => result.counter,
        _ => None,
    }
}

#[test]
fn references_require_a_prior_checked_add_in_their_own_branch() {
    for request in [
        TxnRequest { success: vec![record(1, 0, 0, false), add(1)], ..Default::default() },
        TxnRequest { success: vec![put(HEAD, b"x"), record(0, 0, 0, false)], ..Default::default() },
        TxnRequest {
            success: vec![add(1)],
            failure: vec![record(0, 0, 0, false)],
            ..Default::default()
        },
    ] {
        assert!(admit(&request).is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn references_are_atomic_and_dense_in_memory() -> Result<()> {
    let dir = tempfile::tempdir()?;
    check_appends(&Cluster::start(dir.path(), 1 << 20).await?).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn references_are_atomic_and_dense_on_sorted_runs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    check_appends(&Cluster::start_runs(dir.path(), &[]).await?).await
}

async fn check_appends(cluster: &Cluster) -> Result<()> {
    for success in [
        vec![add(1), record(0, -2, 0, false)],
        vec![add(1), record(0, 0, 0, false), record(0, 0, 0, false)],
        vec![add(u64::MAX), record(0, 1, 0, false)],
    ] {
        assert!(txn(cluster, &ALL, TxnRequest { success, ..Default::default() }).await.is_err());
    }
    let results = futures_util::future::try_join_all((1..=4_u8).map(|writer| async move {
        let register = |node: usize| cluster.runtimes[node].propose(KvCommand::RegisterSession);
        let KvApplyResult::RegisterSession(session) = cluster.group(&ALL).call(register).await??
        else {
            anyhow::bail!("expected a registered session");
        };
        let request = TxnRequest {
            success: batch(writer),
            client_id: session.client_id,
            sequence: 1,
            ..Default::default()
        };
        let committed = txn(cluster, &ALL, request.clone()).await?;
        assert_eq!(txn(cluster, &ALL, request).await?, committed);
        assert!(committed.succeeded);
        Ok::<_, anyhow::Error>((counter(&committed).unwrap(), writer))
    }))
    .await?;
    let mut intervals = results;
    intervals.sort_unstable();
    assert_eq!(intervals.iter().map(|(end, _)| *end).collect::<Vec<_>>(), [256, 512, 768, 1024]);

    let read = txn(
        cluster,
        &ALL,
        TxnRequest {
            success: vec![Op {
                request: basisdb_proto::generated::basisdb::kv::v1::RangeRequest {
                    limit: 1024,
                    ..range(PREFIX, END, 0)
                }
                .into(),
                ..Default::default()
            }],
            ..Default::default()
        },
    )
    .await?;
    let Some(Response::ResponseRange(records)) = &read.responses[0].response else {
        anyhow::bail!("expected records");
    };
    assert!(!records.more);
    assert_eq!(records.kvs.len(), 1024);
    for (index, record) in records.kvs.iter().enumerate() {
        let suffix = (index as u64 + 1).to_be_bytes();
        assert_eq!(record.key, [PREFIX, &suffix].concat());
        assert_eq!(record.value, [intervals[index / usize::from(BATCH)].1]);
    }

    let updated = txn(
        cluster,
        &ALL,
        TxnRequest {
            compare: vec![mod_is(HEAD, 0)],
            success: vec![],
            failure: vec![add(0), record(0, 0, 5, true)],
            ..Default::default()
        },
    )
    .await?;
    assert!(!updated.succeeded);
    assert_eq!(counter(&updated), Some(1024));
    let Some(Response::ResponsePut(replaced)) = &updated.responses[1].response else {
        anyhow::bail!("expected previous record");
    };
    assert_eq!(replaced.prev_kv.value, [intervals[3].1]);

    // A valid reference still cannot hide a range crossing from admission.
    let rejected =
        TxnRequest { success: vec![add(1), record(0, 0, 0, false)], ..Default::default() };
    let dir = tempfile::tempdir()?;
    let split = Cluster::start_split(dir.path(), &["stream/records/\u{1}"]).await?;
    assert!(txn(&split, &ALL, rejected).await.is_err());
    Ok(())
}
