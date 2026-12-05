//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The invariant: the result of a transaction holds at most
//! `MAX_RESULT_BYTES` of key-values, whatever the store holds and however
//! many ops read it. Every replica builds the result when it applies the
//! entry, so the bound is what one entry can cost a replica in memory.
//!
//! The witness is a store just past the budget, on the in-memory store and
//! on runs. Two unlimited ranges over it return less than the budget between
//! them and both report `more`. A delete of all of it that asks for the
//! previous key-values is refused and deletes nothing, and a delete of two
//! keys still returns them.

use anyhow::{Result, bail};
use basisdb_mvcc::{MAX_RESULT_BYTES, MAX_VALUE_BYTES};
use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::op_result::Response;
use basisdb_proto::generated::basisdb::kv::v1::{DeleteRangeOp, Op, TxnRequest};
use connectrpc::ErrorCode;

use super::cluster::Cluster;
use super::versioned::{ALL, put, range, txn};

const START: &[u8] = b"big/";
const END: &[u8] = b"big0";
const KEYS: usize = MAX_RESULT_BYTES / MAX_VALUE_BYTES + 3;
/// As many of the largest value as one transaction's byte limit admits.
const PUTS_PER_TXN: usize = 3;

fn key(i: usize) -> Vec<u8> {
    format!("big/{i:04}").into_bytes()
}

fn read() -> Op {
    Op { request: range(START, END, 0).into(), ..Default::default() }
}

fn delete(key: &[u8], range_end: &[u8]) -> Op {
    let delete = DeleteRangeOp {
        key: key.to_vec(),
        range_end: range_end.to_vec(),
        prev_kv: true,
        ..Default::default()
    };
    Op { request: delete.into(), ..Default::default() }
}

async fn check_result_budget(cluster: &Cluster) -> Result<()> {
    let value = vec![u8::MAX; MAX_VALUE_BYTES];
    let keys: Vec<usize> = (0..KEYS).collect();
    for chunk in keys.chunks(PUTS_PER_TXN) {
        let success = chunk.iter().map(|i| put(&key(*i), &value)).collect();
        txn(cluster, &ALL, TxnRequest { success, ..Default::default() }).await?;
    }

    let request = TxnRequest { success: vec![read(), read()], ..Default::default() };
    let pages = txn(cluster, &ALL, request).await?;
    let mut bytes = 0;
    let mut returned = 0;
    for result in &pages.responses {
        let Some(Response::ResponseRange(page)) = &result.response else {
            bail!("a range answers with a page: {result:?}");
        };
        assert!(page.more, "a page cut at the budget reports more");
        returned += page.kvs.len();
        bytes += page.kvs.iter().map(|kv| kv.key.len() + kv.value.len()).sum::<usize>();
    }
    assert!(bytes <= MAX_RESULT_BYTES, "two ranges returned {bytes} bytes");
    assert!((1..KEYS).contains(&returned), "the ranges returned {returned} of {KEYS} keys");

    let whole = TxnRequest { success: vec![delete(START, END)], ..Default::default() };
    let group = cluster.group(&ALL);
    let refused = group.call(|node| cluster.apis[node].txn_apply(whole.clone())).await?;
    let error = refused.expect_err("a delete whose previous key-values pass the budget");
    assert_eq!(ErrorCode::ResourceExhausted, error.code, "{error:?}");

    let two = TxnRequest { success: vec![delete(&key(0), &key(2))], ..Default::default() };
    let deleted = txn(cluster, &ALL, two).await?;
    let Some(Response::ResponseDeleteRange(result)) = &deleted.responses[0].response else {
        bail!("a delete answers with its count: {deleted:?}");
    };
    assert_eq!(2, result.prev_kvs.len(), "a delete under the budget returns what it replaced");
    assert_eq!(2, result.deleted, "the refused delete removed nothing before this one");
    let left = group.call(|node| cluster.apis[node].range_at(range(START, END, 0))).await??;
    assert_eq!(KEYS as u64 - 2, left.count, "only the two keys are gone");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_txn_result_stays_within_its_budget() -> Result<()> {
    let dir = tempfile::tempdir()?;
    check_result_budget(&Cluster::start(dir.path(), 8192).await?).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_txn_result_stays_within_its_budget_on_runs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    check_result_budget(&Cluster::start_runs(dir.path(), &[]).await?).await
}
