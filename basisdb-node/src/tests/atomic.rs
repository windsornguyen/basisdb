//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use anyhow::{Result, bail};
use basisdb_proto::generated::basisdb::kv::v1::{AtomicOp, Op, TxnRequest, atomic_op};
use connectrpc::ErrorCode;

use super::cluster::Cluster;
use super::versioned::{ALL, range, txn};
use super::wait_for_cluster_leader;
use crate::command::{KvApplyResult, KvCommand};

const WRITERS: u64 = 16;
const ADDS: u64 = 25;
const COUNTER: &[u8] = b"c/hot";

fn atomic(key: &[u8], mutation: atomic_op::Mutation, param: &[u8]) -> Op {
    let atomic = AtomicOp {
        key: key.to_vec(),
        mutation: mutation.into(),
        param: param.to_vec(),
        ..Default::default()
    };
    Op { request: atomic.into(), ..Default::default() }
}

async fn session(cluster: &Cluster) -> Result<u64> {
    let register = |node: usize| cluster.runtimes[node].propose(KvCommand::RegisterSession);
    let KvApplyResult::RegisterSession(session) = cluster.group(&ALL).call(register).await?? else {
        bail!("session proposal returned the wrong result");
    };
    Ok(session.client_id)
}

async fn value(cluster: &Cluster, key: &[u8]) -> Result<Vec<u8>> {
    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let read = cluster.apis[leader].range_at(range(key, b"", 0)).await?;
    Ok(read.kvs.first().map_or_default(|kv| kv.value.clone()))
}

/// The invariant: writers of one key never conflict, because each add reads
/// the value its entry applies to. The witness is 16 writers adding 1 to one
/// counter 25 times each, every transaction taking its success branch with no
/// retry, and the counter reading exactly 400. A session makes a resent
/// transaction apply once, so a leader change cannot count an add twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_concurrent_adds_lose_no_increment() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let one = 1_u64.to_le_bytes();
    let writers = (0..WRITERS).map(|_| async {
        let client_id = session(&cluster).await?;
        for sequence in 1..=ADDS {
            let add = atomic(COUNTER, atomic_op::Mutation::MUTATION_ADD, &one);
            let request =
                TxnRequest { success: vec![add], client_id, sequence, ..Default::default() };
            let response = txn(&cluster, &ALL, request).await?;
            assert!(response.succeeded, "an add has no compare to lose");
        }
        anyhow::Ok(())
    });
    futures_util::future::try_join_all(writers).await?;
    assert_eq!((WRITERS * ADDS).to_le_bytes().to_vec(), value(&cluster, COUNTER).await?);
    Ok(())
}

/// The invariant: each mutation computes its documented value through the
/// API, and a request naming no mutation is refused. The witness is max, min
/// and append-if-fits against known values, an append past the size limit
/// leaving the value as it was, and an unspecified mutation refused as an
/// invalid argument. Bytewise results for every width, and the refusal on a
/// key holding a document, are the MVCC model test's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_mutations_compute_their_documented_values() -> Result<()> {
    use atomic_op::Mutation::{MUTATION_APPEND_IF_FITS, MUTATION_MAX, MUTATION_MIN};
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let apply =
        |ops: Vec<Op>| txn(&cluster, &ALL, TxnRequest { success: ops, ..Default::default() });

    apply(vec![atomic(b"m/max", MUTATION_MAX, &[7, 0])]).await?;
    apply(vec![atomic(b"m/max", MUTATION_MAX, &[3, 1])]).await?;
    apply(vec![atomic(b"m/max", MUTATION_MAX, &[9, 0])]).await?;
    assert_eq!(vec![3, 1], value(&cluster, b"m/max").await?, "259 beats 7 and 9");

    apply(vec![atomic(b"m/min", MUTATION_MIN, &[7, 0])]).await?;
    apply(vec![atomic(b"m/min", MUTATION_MIN, &[3, 1])]).await?;
    assert_eq!(vec![7, 0], value(&cluster, b"m/min").await?);

    let half = vec![b'a'; crate::v1::MAX_VALUE_BYTES / 2];
    apply(vec![atomic(b"m/log", MUTATION_APPEND_IF_FITS, &half)]).await?;
    apply(vec![atomic(b"m/log", MUTATION_APPEND_IF_FITS, &half)]).await?;
    apply(vec![atomic(b"m/log", MUTATION_APPEND_IF_FITS, b"x")]).await?;
    assert_eq!(half.repeat(2), value(&cluster, b"m/log").await?, "the third append would not fit");

    let leader = wait_for_cluster_leader(&cluster.runtimes, &ALL).await?;
    let unknown = TxnRequest {
        success: vec![atomic(b"m/x", atomic_op::Mutation::MUTATION_UNSPECIFIED, b"")],
        ..Default::default()
    };
    let refused = cluster.apis[leader].txn_apply(unknown).await.unwrap_err();
    assert_eq!(ErrorCode::InvalidArgument, refused.code, "{refused:?}");
    Ok(())
}
