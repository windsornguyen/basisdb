//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Txn: admission on the leader, then one deterministic apply.
//!
//! The leader converts the request to the store's transaction and checks
//! its limits before it proposes, so the log only carries transactions that
//! fit one Raft message. The applier evaluates the compares and runs one
//! branch. A failed compare is an answer, `succeeded: false`, not an error.

use std::ops::Bound;

use basisdb_mvcc::json_update::{JsonCheck, JsonMaximum, JsonUpdate};
use basisdb_mvcc::txn::{ValuePatch, check_refs};
use basisdb_mvcc::{
    Compare, CompareResult, KeyRange, KeyRef, KeyValue, MAX_RESULT_BYTES, MAX_VALUE_BYTES,
    Mutation, Op, Response, Target, Txn, Value,
};
use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::compare::TargetUnion;
use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::op::Request;
use basisdb_proto::generated::basisdb::kv::v1::__buffa::oneof::op_result::Response as WireResponse;
use basisdb_proto::generated::basisdb::kv::v1::{
    AtomicOp, AtomicOpResult, Compare as WireCompare, DeleteRangeOpResult, Op as WireOp, OpResult,
    PutOpResult, TxnRequest, TxnResponse, atomic_op, compare,
};
use basisdb_storage::{Engine, Snapshot};
use connectrpc::ConnectError;
use dedalus_raft::LogIndex;
use serde::{Deserialize, Serialize};

use crate::command::{KvApplyResult, KvCommand, KvState, conflict_error, storage_error};
use crate::read_store::ReadStore;
use crate::service::{KvApi, admit_puts};
use crate::session::{MutationRequest, MutationResult};
use crate::v1::{validate_mutation_request, validate_value};
use crate::value::{path_of, value_of};
use crate::versioned::{key_range, page_limit, range_response, validate_key, wire_key_value};

/// Ops across both branches, and compares. With `MAX_TXN_BYTES`, the
/// encoded entry of any transaction fits one Raft message, and `propose`
/// refuses any entry that would not.
pub(crate) const MAX_TXN_OPS: usize = 1024;
/// Key, range end and value bytes across the compares and both branches.
pub(crate) const MAX_TXN_BYTES: usize = 256 * 1024;

/// A transaction as the log carries it: the store's transaction, and what
/// each op's result reports beyond the store's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TxnCommand {
    pub(crate) txn: Txn,
    pub(crate) success: Vec<Report>,
    pub(crate) failure: Vec<Report>,
}

impl TxnCommand {
    /// Every key the transaction compares, reads or writes, as ranges.
    fn key_ranges(&self) -> Vec<KeyRange> {
        let ops = self.txn.success.iter().chain(&self.txn.failure).map(|op| match op {
            Op::Put { key, .. }
            | Op::Atomic { key, .. }
            | Op::CounterAdd { key, .. }
            | Op::JsonUpdate { key, .. } => {
                (Bound::Included(key.clone()), Bound::Included(key.clone()))
            }
            Op::PutRef { key, .. } | Op::PutRefPatched { key, .. } => {
                (Bound::Included(key.encode(0)), Bound::Included(key.encode(u64::MAX)))
            }
            Op::DeleteRange { keys } | Op::Range { keys, .. } => keys.clone(),
        });
        self.txn.compares.iter().map(|compare| compare.keys.clone()).chain(ops).collect()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Report {
    prev_kv: bool,
    keys_only: bool,
    count_only: bool,
}

/// Convert a request and check its limits. Also returns the bytes its puts
/// would add to the store.
pub(crate) fn admit(request: &TxnRequest) -> Result<(TxnCommand, usize), ConnectError> {
    let ops = request.success.len() + request.failure.len();
    if ops > MAX_TXN_OPS {
        return Err(ConnectError::invalid_argument(format!(
            "transaction has {ops} ops; the limit is {MAX_TXN_OPS}"
        )));
    }
    let compares = request.compare.len();
    if compares > MAX_TXN_OPS {
        return Err(ConnectError::invalid_argument(format!(
            "transaction has {compares} compares; the limit is {MAX_TXN_OPS}"
        )));
    }
    let mut bytes = 0;
    let compares = request
        .compare
        .iter()
        .map(|wire| compare_of(wire, &mut bytes))
        .collect::<Result<Vec<_>, _>>()?;
    let (success, success_reports) = branch(&request.success, &mut bytes)?;
    let (failure, failure_reports) = branch(&request.failure, &mut bytes)?;
    if bytes > MAX_TXN_BYTES {
        return Err(ConnectError::invalid_argument(format!(
            "transaction carries {bytes} bytes of keys and values; the limit is {MAX_TXN_BYTES}"
        )));
    }
    let put_bytes = [&success, &failure]
        .into_iter()
        .flatten()
        .map(|op| match op {
            Op::Put { key, value } => key.len() + value.payload_bytes(),
            // These results are sized at apply, so charge for the largest value.
            Op::Atomic { key, mutation: Mutation::AppendIfFits, .. }
            | Op::JsonUpdate { key, .. } => key.len() + MAX_VALUE_BYTES,
            Op::Atomic { key, param, .. } => key.len() + param.len(),
            Op::CounterAdd { key, .. } => key.len() + 8,
            Op::PutRef { key, value } => key.prefix.len() + 8 + value.payload_bytes(),
            Op::PutRefPatched { key, bytes, .. } => key.prefix.len() + 8 + bytes.len(),
            Op::DeleteRange { .. } | Op::Range { .. } => 0,
        })
        .sum();
    let txn = Txn { compares, success, failure };
    Ok((TxnCommand { txn, success: success_reports, failure: failure_reports }, put_bytes))
}

fn compare_of(wire: &WireCompare, bytes: &mut usize) -> Result<Compare, ConnectError> {
    *bytes += wire.key.len() + wire.range_end.len();
    let keys = key_range(&wire.key, &wire.range_end)?;
    let result = match wire.result.as_known() {
        Some(compare::Result::RESULT_EQUAL) => CompareResult::Equal,
        Some(compare::Result::RESULT_NOT_EQUAL) => CompareResult::NotEqual,
        Some(compare::Result::RESULT_GREATER) => CompareResult::Greater,
        Some(compare::Result::RESULT_LESS) => CompareResult::Less,
        None => return Err(ConnectError::invalid_argument("compare result is unknown")),
    };
    // As in etcd, a missing target value compares as zero, or as no bytes.
    let path = path_of(&wire.path, bytes)?;
    if (!path.is_empty() || wire.typed_value.is_set())
        && wire.target.as_known() != Some(compare::Target::TARGET_VALUE)
    {
        return Err(ConnectError::invalid_argument(
            "only value compares accept a path or typed operand",
        ));
    }
    let target = match (wire.target.as_known(), &wire.target_union) {
        (Some(compare::Target::TARGET_VALUE), None) if wire.typed_value.is_set() => {
            Target::Value(value_of(&wire.typed_value, bytes)?)
        }
        (_, Some(_)) if wire.typed_value.is_set() => {
            return Err(ConnectError::invalid_argument("compare has both byte and typed operands"));
        }
        (Some(compare::Target::TARGET_VERSION), None) => Target::Version(0),
        (Some(compare::Target::TARGET_VERSION), Some(TargetUnion::Version(version))) => {
            Target::Version(*version)
        }
        (Some(compare::Target::TARGET_CREATE), None) => Target::Create(0),
        (Some(compare::Target::TARGET_CREATE), Some(TargetUnion::CreateRevision(revision))) => {
            Target::Create(*revision)
        }
        (Some(compare::Target::TARGET_MOD), None) => Target::Mod(0),
        (Some(compare::Target::TARGET_MOD), Some(TargetUnion::ModRevision(revision))) => {
            Target::Mod(*revision)
        }
        (Some(compare::Target::TARGET_VALUE), None) => Target::Value(Value::Bytes(Vec::new())),
        (Some(compare::Target::TARGET_VALUE), Some(TargetUnion::Value(value))) => {
            *bytes += value.len();
            Target::Value(Value::Bytes(value.clone()))
        }
        (None, _) => return Err(ConnectError::invalid_argument("compare target is unknown")),
        (Some(_), Some(_)) => {
            return Err(ConnectError::invalid_argument(
                "compare target and its value name different fields",
            ));
        }
    };
    let target = match target {
        Target::Value(value) if !path.is_empty() => Target::Field { path, value },
        target => target,
    };
    Ok(Compare { keys, target, result })
}

fn branch(wire: &[WireOp], bytes: &mut usize) -> Result<(Vec<Op>, Vec<Report>), ConnectError> {
    let (ops, reports): (Vec<_>, Vec<_>) =
        wire.iter().map(|op| op_of(op, bytes)).collect::<Result<Vec<_>, _>>()?.into_iter().unzip();
    check_refs(&ops).map_err(|error| conflict_error(&error))?;
    Ok((ops, reports))
}

fn op_of(wire: &WireOp, bytes: &mut usize) -> Result<(Op, Report), ConnectError> {
    match &wire.request {
        Some(Request::RequestPut(put)) => {
            let key_ref = if let Some(key) = put.key_ref.as_option() {
                if !put.key.is_empty() {
                    return Err(ConnectError::invalid_argument(
                        "put has both a literal key and a key reference",
                    ));
                }
                let key = KeyRef { prefix: key.prefix.clone(), op: key.op, offset: key.offset };
                if key.prefix.len() > crate::versioned::MAX_STORE_KEY_BYTES - 8 {
                    return Err(ConnectError::invalid_argument(
                        "computed key exceeds the key size limit",
                    ));
                }
                // Include the expanded suffix and space for the reference's wire fields.
                *bytes += key.prefix.len() + 8 + 12;
                Some(key)
            } else {
                validate_key(&put.key)?;
                *bytes += put.key.len();
                None
            };
            let value = if put.typed_value.is_set() {
                if !put.value.is_empty() {
                    return Err(ConnectError::invalid_argument(
                        "put has both byte and typed values",
                    ));
                }
                value_of(&put.typed_value, bytes)?
            } else {
                validate_value(&put.value)?;
                *bytes += put.value.len();
                Value::Bytes(put.value.clone())
            };
            let op = match (key_ref, put.value_patch.as_option(), value) {
                (Some(key), Some(patch), Value::Bytes(value)) => {
                    *bytes += 12;
                    Op::PutRefPatched {
                        key,
                        bytes: value,
                        patch: ValuePatch { op: patch.op, at: patch.at },
                    }
                }
                (_, Some(_), _) => {
                    return Err(ConnectError::invalid_argument(
                        "value patch needs a referenced key and byte value",
                    ));
                }
                (Some(key), None, value) => Op::PutRef { key, value },
                (None, None, value) => Op::Put { key: put.key.clone(), value },
            };
            Ok((op, Report { prev_kv: put.prev_kv, ..Report::default() }))
        }
        Some(Request::RequestAtomic(atomic)) => {
            validate_key(&atomic.key)?;
            validate_value(&atomic.param)?;
            *bytes += atomic.key.len() + atomic.param.len();
            Ok((atomic_of(atomic, bytes)?, Report::default()))
        }
        Some(Request::RequestDeleteRange(delete)) => {
            *bytes += delete.key.len() + delete.range_end.len();
            let keys = key_range(&delete.key, &delete.range_end)?;
            Ok((Op::DeleteRange { keys }, Report { prev_kv: delete.prev_kv, ..Report::default() }))
        }
        Some(Request::RequestRange(range)) => {
            if range.revision != 0 {
                return Err(ConnectError::invalid_argument(
                    "a range in a transaction reads at the transaction's revision, so its revision must be 0",
                ));
            }
            *bytes += range.key.len() + range.range_end.len();
            let keys = key_range(&range.key, &range.range_end)?;
            let report = Report {
                keys_only: range.keys_only,
                count_only: range.count_only,
                ..Report::default()
            };
            Ok((Op::Range { keys, limit: page_limit(range.limit) }, report))
        }
        None => Err(ConnectError::invalid_argument("an op has no request")),
    }
}

fn atomic_of(wire: &AtomicOp, bytes: &mut usize) -> Result<Op, ConnectError> {
    if let Some(update) = wire.json_update.as_option() {
        if wire.mutation.as_known() != Some(atomic_op::Mutation::MUTATION_UPDATE_JSON)
            || !wire.param.is_empty()
        {
            return Err(ConnectError::invalid_argument(
                "json_update requires the JSON mutation and no byte parameter",
            ));
        }
        return json_update(wire.key.clone(), update, bytes);
    }
    let mutation = match wire.mutation.as_known() {
        Some(atomic_op::Mutation::MUTATION_ADD_U64_CHECKED) => {
            let bytes = wire.param.as_slice().try_into().map_err(|_| {
                ConnectError::invalid_argument("checked counter add needs an eight-byte parameter")
            })?;
            return Ok(Op::CounterAdd { key: wire.key.clone(), delta: u64::from_le_bytes(bytes) });
        }
        Some(atomic_op::Mutation::MUTATION_ADD) => Mutation::Add,
        Some(atomic_op::Mutation::MUTATION_MAX) => Mutation::Max,
        Some(atomic_op::Mutation::MUTATION_MIN) => Mutation::Min,
        Some(atomic_op::Mutation::MUTATION_APPEND_IF_FITS) => Mutation::AppendIfFits,
        Some(
            atomic_op::Mutation::MUTATION_UNSPECIFIED | atomic_op::Mutation::MUTATION_UPDATE_JSON,
        )
        | None => {
            return Err(ConnectError::invalid_argument("an atomic op names no known mutation"));
        }
    };
    Ok(Op::Atomic { key: wire.key.clone(), mutation, param: wire.param.clone() })
}

fn json_update(
    key: Vec<u8>,
    wire: &basisdb_proto::generated::basisdb::kv::v1::JsonUpdate,
    bytes: &mut usize,
) -> Result<Op, ConnectError> {
    if wire.checks.len() > 32 || (wire.maximum.is_empty() && wire.floor != 0) {
        return Err(ConnectError::invalid_argument("invalid JSON update"));
    }
    *bytes += wire.counter.len() + wire.maximum.len() + wire.set.len() + 24;
    let checks = wire
        .checks
        .iter()
        .map(|check| {
            *bytes += check.field.len() + check.value.len() + 8;
            JsonCheck {
                field: check.field.clone(),
                value: check.value.clone(),
                allow_missing: check.allow_missing,
            }
        })
        .collect();
    if *bytes > MAX_TXN_BYTES {
        return Err(ConnectError::invalid_argument(
            "JSON update exceeds the transaction byte limit",
        ));
    }
    let update = JsonUpdate {
        checks,
        counter: wire.counter.clone(),
        delta: wire.delta,
        limit: wire.limit,
        maximum: (!wire.maximum.is_empty())
            .then(|| JsonMaximum { field: wire.maximum.clone(), floor: wire.floor }),
        set: wire.set.clone(),
    };
    if !update.valid() {
        return Err(ConnectError::invalid_argument("invalid JSON fields in update"));
    }
    Ok(Op::JsonUpdate { key, update })
}

impl KvApi {
    pub(crate) async fn txn_apply(&self, request: TxnRequest) -> Result<TxnResponse, ConnectError> {
        if request.client_id != 0 || request.sequence != 0 {
            validate_mutation_request(request.client_id, request.sequence)?;
        }
        let (txn, put_bytes) = admit(&request)?;
        let range = self.ranges.for_keys(&txn.key_ranges())?;
        admit_puts(range, put_bytes).await?;
        let command =
            KvCommand::Txn { client_id: request.client_id, sequence: request.sequence, txn };
        match range.runtime.propose(command).await? {
            KvApplyResult::Txn(response) => Ok(response),
            _ => Err(ConnectError::internal("Raft txn command mismatch")),
        }
    }
}

impl KvState {
    /// Apply a transaction at `index`. With a session, a retried sequence
    /// returns the first result.
    pub(crate) async fn apply_txn(
        &mut self,
        index: LogIndex,
        client_id: u64,
        sequence: u64,
        command: TxnCommand,
        engine: Option<&mut Engine>,
    ) -> Result<KvApplyResult, ConnectError> {
        let request = (client_id != 0).then(|| MutationRequest::Txn(command.clone()));
        if let Some(request) = &request {
            validate_mutation_request(client_id, sequence)?;
            match self.cached(client_id, sequence, request)? {
                Some(MutationResult::Txn(response)) => return Ok(KvApplyResult::Txn(response)),
                Some(_) => return Err(ConnectError::internal("session result mismatch")),
                None => {}
            }
        }
        let TxnCommand { txn, success, failure } = command;
        let store = self.read_store();
        let before = store.applied();
        // Both branches are read before the first write, so a transaction
        // refused for the size of its previous key-values changes nothing.
        let held = previous(&store, before, &txn.success, &success).await?;
        let failed = previous(&store, before, &txn.failure, &failure).await?;
        let outcome = self.apply_operations(index, txn, engine).await?;
        let (reports, previous) =
            if outcome.succeeded { (success, held) } else { (failure, failed) };
        let mut responses = Vec::with_capacity(reports.len());
        for ((response, report), read) in outcome.responses.into_iter().zip(reports).zip(previous) {
            let prev = match (read, &response) {
                (Some(kvs), _) => kvs,
                // The branch computed this key, so it is read only now.
                (None, Response::PutRef(key)) if report.prev_kv => {
                    let pin = store.pin(before).map_err(storage_error)?;
                    pin.get(key).await.map_err(storage_error)?.into_iter().collect()
                }
                (None, _) => Vec::new(),
            };
            responses.push(op_result(index, response, report, prev));
        }
        self.changes.publish(outcome.events);
        let response = TxnResponse {
            revision: index,
            succeeded: outcome.succeeded,
            responses,
            ..Default::default()
        };
        if let Some(request) = request {
            self.record_result(
                client_id,
                sequence,
                request,
                MutationResult::Txn(response.clone()),
            )?;
        }
        Ok(KvApplyResult::Txn(response))
    }
}

/// For each op whose result reports previous key-values, what the store
/// holds at `before` under the keys it replaces. Only such an op pins `before`.
/// A delete replaces a range, so a branch's deletes share the result budget.
async fn previous(
    store: &ReadStore,
    before: LogIndex,
    ops: &[Op],
    reports: &[Report],
) -> Result<Vec<Option<Vec<KeyValue>>>, ConnectError> {
    let pin = || store.pin(before).map_err(storage_error);
    let mut budget = MAX_RESULT_BYTES;
    let mut previous = Vec::with_capacity(ops.len());
    for (op, report) in ops.iter().zip(reports) {
        previous.push(match op {
            Op::Put { key, .. } if report.prev_kv => {
                Some(pin()?.get(key).await.map_err(storage_error)?.into_iter().collect())
            }
            Op::DeleteRange { keys } if report.prev_kv => {
                let read = pin()?.scan_within(keys.clone(), &mut budget).await;
                let kvs = read.map_err(storage_error)?;
                Some(kvs.ok_or_else(|| {
                    ConnectError::resource_exhausted(format!(
                        "the previous key-values of the transaction's deletes exceed \
                         {MAX_RESULT_BYTES} bytes; delete smaller ranges or leave out prev_kv"
                    ))
                })?)
            }
            _ => None,
        });
    }
    Ok(previous)
}

fn op_result(
    revision: LogIndex,
    response: Response,
    report: Report,
    previous: Vec<basisdb_mvcc::KeyValue>,
) -> OpResult {
    let mut previous = previous.into_iter().map(|kv| wire_key_value(kv, false)).collect::<Vec<_>>();
    let response = match response {
        Response::Put | Response::PutRef(_) => {
            WireResponse::from(PutOpResult { prev_kv: previous.pop().into(), ..Default::default() })
        }
        Response::Atomic => WireResponse::from(AtomicOpResult::default()),
        Response::CounterAdd(counter) => {
            WireResponse::from(AtomicOpResult { counter: Some(counter), ..Default::default() })
        }
        Response::JsonUpdate { counter, maximum } => WireResponse::from(AtomicOpResult {
            counter: Some(counter),
            maximum,
            ..Default::default()
        }),
        Response::DeleteRange { deleted } => WireResponse::from(DeleteRangeOpResult {
            deleted,
            prev_kvs: previous,
            ..Default::default()
        }),
        // Inside a transaction, count is the number of keys the range returned.
        Response::Range(page) => {
            let count = page.kvs.len();
            WireResponse::from(range_response(
                revision,
                page,
                count,
                report.keys_only,
                report.count_only,
            ))
        }
    };
    OpResult { response: Some(response), ..Default::default() }
}
