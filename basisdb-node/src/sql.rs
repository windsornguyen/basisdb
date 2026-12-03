//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! SQL tables on the replicated store: a statement reads a linearizable
//! snapshot of the range holding every SQL key and commits through the same
//! path as the Txn RPC, so admission, limits, routing and dedup apply.

use std::ops::Bound;

use basisdb_mvcc::{CompareResult, KeyRange, Op, Target, Txn};
use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::compare::TargetUnion;
use basisdb_proto::generated::basisdb::kv::v1::{
    Compare as WireCompare, DeleteRangeOp, Op as WireOp, PutOp, TxnRequest, compare,
};
use basisdb_sql::kv::{Kv, KvError, keys};
use connectrpc::{ConnectError, ErrorCode};

use crate::service::KvApi;

impl Kv for KvApi {
    async fn snapshot(&self) -> Result<Box<dyn basisdb_sql::kv::Snapshot>, KvError> {
        let range = self.ranges.for_span(&keys::all()).map_err(|e| internal(&e))?;
        range.runtime.read_index().await.map_err(|e| KvError::Unavailable(e.to_string()))?;
        let state = range.state.read().await;
        if let Some(reader) = &state.runs {
            let pin = reader
                .pin(reader.applied())
                .map_err(|error| KvError::Internal(error.to_string()))?;
            return Ok(Box::new(RunSnapshot(pin)));
        }
        state
            .store
            .pin_shared(state.store.applied())
            .map(|pin| Box::new(pin) as Box<dyn basisdb_sql::kv::Snapshot>)
            .map_err(|e| KvError::Internal(e.to_string()))
    }

    async fn commit(&self, txn: Txn) -> Result<bool, KvError> {
        let request = request_of(&txn)?;
        let response = self.txn_apply(request).await.map_err(|e| commit_error(&e))?;
        Ok(response.succeeded)
    }
}

/// The Txn RPC request that runs `txn`. SQL writes only put typed values,
/// delete ranges, and compare revisions.
pub(crate) fn request_of(txn: &Txn) -> Result<TxnRequest, KvError> {
    if !txn.failure.is_empty() {
        return Err(KvError::Internal("a SQL transaction has no failure branch".into()));
    }
    let compare = txn.compares.iter().map(compare_of).collect::<Result<_, _>>()?;
    let success = txn.success.iter().map(op_of).collect::<Result<_, _>>()?;
    Ok(TxnRequest { compare, success, ..Default::default() })
}

fn compare_of(compare: &basisdb_mvcc::Compare) -> Result<WireCompare, KvError> {
    let (target, target_union) = match compare.target {
        Target::Create(revision) => {
            (compare::Target::TARGET_CREATE, TargetUnion::CreateRevision(revision))
        }
        Target::Mod(revision) => (compare::Target::TARGET_MOD, TargetUnion::ModRevision(revision)),
        Target::Version(version) => {
            (compare::Target::TARGET_VERSION, TargetUnion::Version(version))
        }
        Target::Value(_) | Target::Field { .. } => {
            return Err(KvError::Internal("SQL never compares values".into()));
        }
    };
    let result = match compare.result {
        CompareResult::Equal => compare::Result::RESULT_EQUAL,
        CompareResult::NotEqual => compare::Result::RESULT_NOT_EQUAL,
        CompareResult::Greater => compare::Result::RESULT_GREATER,
        CompareResult::Less => compare::Result::RESULT_LESS,
    };
    let (key, range_end) = wire_range(&compare.keys)?;
    Ok(WireCompare {
        result: result.into(),
        target: target.into(),
        key,
        range_end,
        target_union: Some(target_union),
        ..Default::default()
    })
}

fn op_of(op: &Op) -> Result<WireOp, KvError> {
    match op {
        Op::Put { key, value } => {
            let typed_value = Some(crate::value::wire_value(value.clone()));
            let put =
                PutOp { key: key.clone(), typed_value: typed_value.into(), ..Default::default() };
            Ok(WireOp { request: put.into(), ..Default::default() })
        }
        Op::DeleteRange { keys } => {
            let (key, range_end) = wire_range(keys)?;
            let delete = DeleteRangeOp { key, range_end, ..Default::default() };
            Ok(WireOp { request: delete.into(), ..Default::default() })
        }
        Op::Atomic { .. }
        | Op::Range { .. }
        | Op::CounterAdd { .. }
        | Op::PutRef { .. }
        | Op::JsonUpdate { .. }
        | Op::PutRefPatched { .. } => Err(KvError::Internal(format!("SQL never writes {op:?}"))),
    }
}

/// The etcd form of a key range: one key has an empty end, else the end is
/// exclusive.
fn wire_range(keys: &KeyRange) -> Result<(Vec<u8>, Vec<u8>), KvError> {
    match keys {
        (Bound::Included(key), Bound::Included(last)) if key == last => {
            Ok((key.clone(), Vec::new()))
        }
        (Bound::Included(start), Bound::Excluded(end)) => Ok((start.clone(), end.clone())),
        other => Err(KvError::Internal(format!("SQL never names the key range {other:?}"))),
    }
}

/// A refusal before the entry is appended wrote nothing. After the append a
/// timeout, a lost leadership or a superseded entry may still commit, and an
/// aborted proposal cannot say which side of the append it failed on.
fn commit_error(error: &ConnectError) -> KvError {
    match error.code {
        ErrorCode::InvalidArgument => KvError::Limit(error.to_string()),
        ErrorCode::FailedPrecondition | ErrorCode::ResourceExhausted => {
            KvError::Unavailable(error.to_string())
        }
        _ => KvError::Ambiguous(error.to_string()),
    }
}

fn internal(error: &ConnectError) -> KvError {
    KvError::Internal(error.to_string())
}

struct RunSnapshot(basisdb_storage::EnginePin);

#[async_trait::async_trait]
impl basisdb_sql::kv::Snapshot for RunSnapshot {
    fn version(&self) -> basisdb_mvcc::Version {
        basisdb_storage::Snapshot::version(&self.0)
    }

    async fn get(&self, key: &[u8]) -> Result<Option<basisdb_mvcc::KeyValue>, KvError> {
        basisdb_storage::Snapshot::get(&self.0, key)
            .await
            .map_err(|error| KvError::Internal(error.to_string()))
    }

    async fn scan(&self, keys: &KeyRange, limit: usize) -> Result<basisdb_mvcc::Page, KvError> {
        basisdb_storage::Snapshot::scan(&self.0, keys, limit)
            .await
            .map_err(|error| KvError::Internal(error.to_string()))
    }
}
