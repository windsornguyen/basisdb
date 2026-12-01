//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Typed field guards pass through admission, replication and public reads.

use anyhow::Result;
use basisdb_mvcc::Value;
use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::path_segment::Step;
use basisdb_proto::generated::basisdb::kv::v1::{
    Compare, Op, PathSegment, PutOp, TxnRequest, compare,
};
use futures_util::StreamExt;

use super::cluster::Cluster;
use super::until;
use super::versioned::{ALL, range, txn};
use crate::txn::admit;
use crate::value::{value_of, wire_value};

fn account(balance: i64) -> Value {
    Value::Map(std::collections::BTreeMap::from([("balance".to_owned(), Value::Int(balance))]))
}

fn put(key: &[u8], balance: i64) -> Op {
    let put = PutOp {
        key: key.to_vec(),
        typed_value: wire_value(account(balance)).into(),
        ..Default::default()
    };
    Op { request: put.into(), ..Default::default() }
}

fn guard() -> Compare {
    Compare {
        key: b"a".to_vec(),
        target: compare::Target::TARGET_VALUE.into(),
        result: compare::Result::RESULT_GREATER.into(),
        path: vec![PathSegment {
            step: Some(Step::Key("balance".to_owned())),
            ..Default::default()
        }],
        typed_value: wire_value(Value::Int(9)).into(),
        ..Default::default()
    }
}

/// Every replica evaluates the same field guard, and typed events and reads
/// expose both sides of a transfer only when the success branch applies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn field_guard_replicates_the_selected_transfer_branch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 1 << 20).await?;
    verify_transfer(&cluster).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn field_guard_replicates_on_sorted_runs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start_runs(dir.path(), &[]).await?;
    verify_transfer(&cluster).await
}

async fn verify_transfer(cluster: &Cluster) -> Result<()> {
    txn(
        cluster,
        &ALL,
        TxnRequest { success: vec![put(b"a", 25), put(b"b", 5)], ..Default::default() },
    )
    .await?;
    let mut watch = cluster.apis[0]
        .watch_from(basisdb_proto::generated::basisdb::kv::v1::WatchRequest {
            key: b"a".to_vec(),
            start_revision: 1,
            ..Default::default()
        })
        .await?;
    let event =
        tokio::time::timeout(std::time::Duration::from_secs(5), watch.next()).await?.unwrap()?;
    assert_eq!(value_of(&event.events[0].kv.typed_value, &mut 0)?, account(25));
    let request = TxnRequest {
        compare: vec![guard()],
        success: vec![put(b"a", 15), put(b"b", 15)],
        ..Default::default()
    };
    let committed = txn(cluster, &ALL, request).await?;
    assert!(committed.succeeded);
    until(&cluster.runtimes.iter().map(AsRef::as_ref).collect::<Vec<_>>(), || async {
        Ok(cluster
            .states
            .iter()
            .all(|state| state.try_read().is_ok_and(|state| state.applied >= committed.revision)))
    })
    .await?;
    for api in &cluster.apis {
        for (key, expected) in [(b"a", 15), (b"b", 15)] {
            let response = api.range_at(range(key, b"", committed.revision)).await?;
            assert_eq!(value_of(&response.kvs[0].typed_value, &mut 0)?, account(expected));
        }
    }
    let rejected = txn(
        cluster,
        &ALL,
        TxnRequest {
            compare: vec![Compare { typed_value: wire_value(Value::Int(100)).into(), ..guard() }],
            success: vec![put(b"a", -85)],
            ..Default::default()
        },
    )
    .await?;
    assert!(!rejected.succeeded);
    Ok(())
}

/// Paths and typed operands cannot silently change metadata comparisons,
/// and old byte-only requests retain their original representation.
#[test]
fn field_guard_admission_rejects_ambiguous_inputs() {
    let mut compare = guard();
    compare.target = compare::Target::TARGET_MOD.into();
    assert!(admit(&TxnRequest { compare: vec![compare], ..Default::default() }).is_err());
    let mut compare = guard();
    compare.path = vec![PathSegment::default()];
    assert!(admit(&TxnRequest { compare: vec![compare], ..Default::default() }).is_err());
    let request =
        TxnRequest { success: vec![super::versioned::put(b"a", b"bytes")], ..Default::default() };
    let (command, _) = admit(&request).unwrap();
    assert!(
        matches!(&command.txn.success[0], basisdb_mvcc::Op::Put { value: Value::Bytes(value), .. } if value == b"bytes")
    );
}

/// Every typed kind survives conversion, and admission refuses malformed or
/// oversized operands before a replicated command is created.
#[test]
fn typed_values_preserve_kinds_and_enforce_limits() -> Result<()> {
    use basisdb_mvcc::OrderedF64;
    use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::compare::TargetUnion;
    use basisdb_proto::generated::basisdb::kv::v1::TypedValue;

    for value in [
        Value::Null,
        Value::Bool(false),
        Value::Int(i64::MIN),
        Value::Int(i64::MAX),
        Value::Float(OrderedF64::new(-0.0)),
        Value::Float(OrderedF64::new(f64::NAN)),
        Value::Str("hello".to_owned()),
        Value::Bytes(vec![0, 255]),
        Value::List(vec![account(10)]),
        account(25),
    ] {
        let wire = wire_value(value.clone());
        assert_eq!(value_of(&wire, &mut 0)?, value);
    }
    assert!(value_of(&TypedValue::default(), &mut 0).is_err());
    assert!(value_of(&wire_value(Value::Bytes(vec![0; 65536])), &mut 0).is_err());
    let mut deep = Value::Null;
    for _ in 0..66 {
        deep = Value::List(vec![deep]);
    }
    assert!(value_of(&wire_value(deep), &mut 0).is_err());
    let mut compare = guard();
    compare.target_union = Some(TargetUnion::Value(vec![]));
    assert!(admit(&TxnRequest { compare: vec![compare], ..Default::default() }).is_err());
    let mut compare = guard();
    compare.path =
        vec![PathSegment { step: Some(Step::Key("x".to_owned())), ..Default::default() }; 65];
    assert!(admit(&TxnRequest { compare: vec![compare], ..Default::default() }).is_err());
    Ok(())
}
