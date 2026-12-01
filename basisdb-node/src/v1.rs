//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The v1 KV calls, served from the versioned store.
//!
//! A v1 name is the store key `namespace NUL key`, so a namespace's keys sort
//! together. A record's generation is the revision of the write that last
//! changed it, and its `ETag` names that revision. Conditional writes are
//! transactions whose compares check the revision or the key's absence.

use std::ops::Bound;

use basisdb_mvcc::{Compare, CompareResult, KeyRange, KeyValue, Op, Target, Txn, Value};
use basisdb_proto::generated::basisdb::kv::v1::{DeleteResponse, PutResponse};
use basisdb_storage::{Engine, Snapshot};
use connectrpc::ConnectError;
use dedalus_raft::LogIndex;
use serde::{Deserialize, Serialize};

use crate::command::{KvApplyResult, KvState, storage_error};
use crate::session::{MutationRejection, MutationRequest, MutationResult};

pub(crate) use basisdb_mvcc::MAX_VALUE_BYTES;
pub(crate) const MAX_NAMESPACE_BYTES: usize = 255;
pub(crate) const MAX_KEY_BYTES: usize = 1024;
pub(crate) const MAX_ETAG_BYTES: usize = 128;
const SEPARATOR: u8 = 0;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct KvName {
    pub(crate) namespace: String,
    pub(crate) key: String,
}

impl KvName {
    pub(crate) fn new(namespace: &str, key: &str) -> Result<Self, ConnectError> {
        if namespace.is_empty() {
            return Err(ConnectError::invalid_argument("namespace must not be empty"));
        }
        if namespace.len() > MAX_NAMESPACE_BYTES {
            return Err(ConnectError::invalid_argument("namespace exceeds 255-byte limit"));
        }
        // The separator ends the namespace in a store key.
        if namespace.as_bytes().contains(&SEPARATOR) {
            return Err(ConnectError::invalid_argument("namespace must not contain NUL"));
        }
        if key.is_empty() {
            return Err(ConnectError::invalid_argument("key must not be empty"));
        }
        if key.len() > MAX_KEY_BYTES {
            return Err(ConnectError::invalid_argument("key exceeds 1024-byte limit"));
        }
        Ok(Self { namespace: namespace.to_owned(), key: key.to_owned() })
    }

    pub(crate) fn store_key(&self) -> Vec<u8> {
        namespace_key(&self.namespace, &self.key)
    }

    /// The v1 name of a store key, if it has one.
    pub(crate) fn from_store_key(key: &[u8]) -> Option<Self> {
        let split = key.iter().position(|byte| *byte == SEPARATOR)?;
        let namespace = std::str::from_utf8(&key[..split]).ok()?;
        let key = std::str::from_utf8(&key[split + 1..]).ok()?;
        Self::new(namespace, key).ok()
    }
}

/// The store key of `key` in `namespace`, which may be a key prefix.
pub(crate) fn namespace_key(namespace: &str, key: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(namespace.len() + 1 + key.len());
    bytes.extend_from_slice(namespace.as_bytes());
    bytes.push(SEPARATOR);
    bytes.extend_from_slice(key.as_bytes());
    bytes
}

/// The first key past every key that starts with `prefix`, or `None` when
/// no key is.
pub(crate) fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|byte| *byte != u8::MAX)?;
    let mut end = prefix[..=last].to_vec();
    end[last] += 1;
    Some(end)
}

/// The keys that start with `prefix`.
pub(crate) fn prefix_range(prefix: Vec<u8>) -> KeyRange {
    let end = prefix_end(&prefix).map_or(Bound::Unbounded, Bound::Excluded);
    (Bound::Included(prefix), end)
}

/// A record as the v1 calls show it.
pub(crate) struct KvRecord {
    pub(crate) body: Vec<u8>,
    pub(crate) etag: String,
    pub(crate) generation: u64,
}

impl KvRecord {
    pub(crate) fn new(kv: KeyValue) -> Result<Self, ConnectError> {
        let body = value_bytes(kv.record.value)?;
        Ok(Self { body, etag: etag_for(kv.mod_revision), generation: kv.mod_revision })
    }
}

/// Every value the node writes is bytes.
pub(crate) fn value_bytes(value: Value) -> Result<Vec<u8>, ConnectError> {
    let Value::Bytes(bytes) = value else {
        return Err(ConnectError::internal("a stored value is not bytes"));
    };
    Ok(bytes)
}

impl KvState {
    /// The newest record of `name`.
    pub(crate) async fn record(&self, name: &KvName) -> Result<Option<KvRecord>, ConnectError> {
        let store = self.read_store();
        let pin = store.pin(store.applied()).map_err(storage_error)?;
        let found = pin.get(&name.store_key()).await;
        found.map_err(storage_error)?.map(KvRecord::new).transpose()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn apply_put(
        &mut self,
        index: LogIndex,
        client_id: u64,
        sequence: u64,
        namespace: &str,
        key: &str,
        body: Vec<u8>,
        if_match: &str,
        if_none_match: bool,
        engine: Option<&mut Engine>,
    ) -> Result<KvApplyResult, ConnectError> {
        validate_mutation_request(client_id, sequence)?;
        validate_put_preconditions(if_match, if_none_match)?;
        validate_value(&body)?;

        let name = KvName::new(namespace, key)?;
        let request = MutationRequest::Put {
            name: name.clone(),
            body: body.clone(),
            if_match: if_match.to_owned(),
            if_none_match,
        };
        if let Some(response) = self.cached_put(client_id, sequence, &request)? {
            return Ok(KvApplyResult::Put(response));
        }

        let rejection = if if_none_match {
            MutationRejection::KeyExists
        } else {
            MutationRejection::EtagMismatch
        };
        let Some(compares) = preconditions(&name, if_match, if_none_match) else {
            return self.reject(client_id, sequence, request, rejection);
        };
        let size = body_len(&body)?;
        let put = Op::Put { key: name.store_key(), value: Value::Bytes(body) };
        let txn = Txn { compares, success: vec![put], failure: Vec::new() };
        if !self.write(index, txn, engine).await? {
            return self.reject(client_id, sequence, request, rejection);
        }
        let response = PutResponse {
            namespace: name.namespace,
            key: name.key,
            etag: etag_for(index),
            generation: index,
            size,
            ..Default::default()
        };
        self.record_result(client_id, sequence, request, MutationResult::Put(response.clone()))?;
        Ok(KvApplyResult::Put(response))
    }

    pub(crate) async fn apply_delete(
        &mut self,
        index: LogIndex,
        client_id: u64,
        sequence: u64,
        namespace: &str,
        key: &str,
        if_match: &str,
        engine: Option<&mut Engine>,
    ) -> Result<KvApplyResult, ConnectError> {
        validate_mutation_request(client_id, sequence)?;
        validate_etag(if_match)?;

        let name = KvName::new(namespace, key)?;
        let request = MutationRequest::Delete { name: name.clone(), if_match: if_match.to_owned() };
        if let Some(response) = self.cached_delete(client_id, sequence, &request)? {
            return Ok(KvApplyResult::Delete(response));
        }

        let Some(compares) = preconditions(&name, if_match, false) else {
            return self.reject(client_id, sequence, request, MutationRejection::EtagMismatch);
        };
        let previous = self.record(&name).await?;
        let key = name.store_key();
        let delete = Op::DeleteRange { keys: (Bound::Included(key.clone()), Bound::Included(key)) };
        let txn = Txn { compares, success: vec![delete], failure: Vec::new() };
        if !self.write(index, txn, engine).await? {
            return self.reject(client_id, sequence, request, MutationRejection::EtagMismatch);
        }
        let response = DeleteResponse {
            namespace: name.namespace,
            key: name.key,
            deleted: previous.is_some(),
            etag: previous.as_ref().map_or_default(|record| record.etag.clone()),
            generation: previous.map_or(0, |record| record.generation),
            ..Default::default()
        };
        self.record_result(client_id, sequence, request, MutationResult::Delete(response.clone()))?;
        Ok(KvApplyResult::Delete(response))
    }

    /// Apply a v1 write to the store and publish what it wrote. True if
    /// its preconditions held.
    async fn write(
        &mut self,
        index: LogIndex,
        txn: Txn,
        engine: Option<&mut Engine>,
    ) -> Result<bool, ConnectError> {
        let outcome = self.apply_operations(index, txn, engine).await?;
        self.changes.publish(outcome.events);
        Ok(outcome.succeeded)
    }

    fn cached_put(
        &self,
        client_id: u64,
        sequence: u64,
        request: &MutationRequest,
    ) -> Result<Option<PutResponse>, ConnectError> {
        match self.cached(client_id, sequence, request)? {
            Some(MutationResult::Put(response)) => Ok(Some(response)),
            Some(MutationResult::Rejected(rejection)) => Err(rejection.connect_error()),
            Some(_) => Err(ConnectError::internal("session result mismatch")),
            None => Ok(None),
        }
    }

    fn cached_delete(
        &self,
        client_id: u64,
        sequence: u64,
        request: &MutationRequest,
    ) -> Result<Option<DeleteResponse>, ConnectError> {
        match self.cached(client_id, sequence, request)? {
            Some(MutationResult::Delete(response)) => Ok(Some(response)),
            Some(MutationResult::Rejected(rejection)) => Err(rejection.connect_error()),
            Some(_) => Err(ConnectError::internal("session result mismatch")),
            None => Ok(None),
        }
    }
}

/// The compares a v1 write's preconditions become, or `None` when no
/// revision has the `ETag` in `if_match`, so the write cannot succeed.
fn preconditions(name: &KvName, if_match: &str, if_none_match: bool) -> Option<Vec<Compare>> {
    let target = if if_none_match {
        Target::Version(0)
    } else if if_match.is_empty() {
        return Some(Vec::new());
    } else {
        Target::Mod(revision_of(if_match)?)
    };
    let key = name.store_key();
    let keys = (Bound::Included(key.clone()), Bound::Included(key));
    Some(vec![Compare { keys, target, result: CompareResult::Equal }])
}

pub(crate) fn validate_mutation_request(client_id: u64, sequence: u64) -> Result<(), ConnectError> {
    if client_id == 0 {
        return Err(ConnectError::invalid_argument("client_id must be registered"));
    }
    if sequence == 0 {
        return Err(ConnectError::invalid_argument("sequence must be positive"));
    }
    Ok(())
}

pub(crate) fn validate_put_preconditions(
    if_match: &str,
    if_none_match: bool,
) -> Result<(), ConnectError> {
    validate_etag(if_match)?;
    if !if_match.is_empty() && if_none_match {
        return Err(ConnectError::invalid_argument(
            "if_match and if_none_match are mutually exclusive",
        ));
    }
    Ok(())
}

pub(crate) fn validate_etag(etag: &str) -> Result<(), ConnectError> {
    if etag.len() > MAX_ETAG_BYTES {
        return Err(ConnectError::invalid_argument("ETag exceeds 128-byte limit"));
    }
    Ok(())
}

pub(crate) fn validate_value(body: &[u8]) -> Result<(), ConnectError> {
    if body.len() > MAX_VALUE_BYTES {
        return Err(ConnectError::resource_exhausted("value exceeds 65536-byte limit"));
    }
    Ok(())
}

pub(crate) fn etag_for(revision: u64) -> String {
    // Persisted conditional commands compare these bytes again during replay.
    format!("\"c9-{revision}\"")
}

/// The revision `etag` names, if `etag_for` made it.
fn revision_of(etag: &str) -> Option<u64> {
    let revision = etag.strip_prefix("\"c9-")?.strip_suffix('"')?.parse().ok()?;
    (etag_for(revision) == etag).then_some(revision)
}

pub(crate) fn body_len(body: &[u8]) -> Result<u64, ConnectError> {
    u64::try_from(body.len()).map_err(|_| ConnectError::resource_exhausted("value too large"))
}

pub(crate) fn key_not_found() -> ConnectError {
    ConnectError::not_found("key not found")
}
