//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Range and Compact, and the conversions every versioned call shares.
//!
//! A revision is the log index of the entry that wrote a key. Entries that
//! write no key, such as sessions and membership, leave the store's
//! revision behind the applied index. The state at any index between the
//! two is the state at the store's revision, so a read at such an index
//! reads there.

use std::ops::Bound;

use basisdb_mvcc::{KeyRange, KeyValue, Page, Value};
use basisdb_proto::generated::basisdb::kv::v1::{
    CompactRequest, CompactResponse, KeyValue as WireKeyValue, RangeRequest, RangeResponse,
};
use basisdb_storage::{Engine, Snapshot};
use connectrpc::ConnectError;
use dedalus_raft::LogIndex;

use crate::command::{KvApplyResult, KvCommand, KvState, storage_error, version_error};
use crate::service::KvApi;
use crate::v1::{MAX_KEY_BYTES, MAX_NAMESPACE_BYTES};

/// Long enough for every v1 name, so a transaction can write any key v1 can.
pub(crate) const MAX_STORE_KEY_BYTES: usize = MAX_NAMESPACE_BYTES + 1 + MAX_KEY_BYTES;

/// etcd's ranges: an empty `range_end` is the key alone, a `range_end` of
/// one NUL byte is every key from `key` on, and any other is `[key, range_end)`.
pub(crate) fn key_range(key: &[u8], range_end: &[u8]) -> Result<KeyRange, ConnectError> {
    validate_key(key)?;
    let start = Bound::Included(key.to_vec());
    Ok(match range_end {
        [] => (start, Bound::Included(key.to_vec())),
        [0] => (start, Bound::Unbounded),
        end => (start, Bound::Excluded(end.to_vec())),
    })
}

pub(crate) fn validate_key(key: &[u8]) -> Result<(), ConnectError> {
    if key.is_empty() {
        return Err(ConnectError::invalid_argument("key must not be empty"));
    }
    if key.len() > MAX_STORE_KEY_BYTES {
        return Err(ConnectError::invalid_argument(format!(
            "key exceeds {MAX_STORE_KEY_BYTES}-byte limit"
        )));
    }
    Ok(())
}

pub(crate) fn wire_key_value(kv: KeyValue, keys_only: bool) -> WireKeyValue {
    let (value, typed_value) = if keys_only {
        (Vec::new(), buffa::MessageField::default())
    } else {
        match kv.record.value {
            Value::Bytes(bytes) => (bytes, buffa::MessageField::default()),
            value => (Vec::new(), crate::value::wire_value(value).into()),
        }
    };
    WireKeyValue {
        key: kv.key,
        value,
        typed_value,
        create_revision: kv.record.create_revision,
        mod_revision: kv.mod_revision,
        version: kv.record.version,
        ..Default::default()
    }
}

/// A page as a range response at `revision` that counts `count` keys.
pub(crate) fn range_response(
    revision: LogIndex,
    page: Page,
    count: usize,
    keys_only: bool,
    count_only: bool,
) -> RangeResponse {
    let kvs = if count_only {
        Vec::new()
    } else {
        page.kvs.into_iter().map(|kv| wire_key_value(kv, keys_only)).collect()
    };
    RangeResponse {
        revision,
        kvs,
        more: page.more && !count_only,
        count: count as u64,
        ..Default::default()
    }
}

/// Zero means no limit.
pub(crate) fn page_limit(limit: u64) -> usize {
    match limit {
        0 => usize::MAX,
        limit => usize::try_from(limit).unwrap_or(usize::MAX),
    }
}

impl KvApi {
    #[cfg(test)]
    pub(crate) async fn range_at(
        &self,
        request: RangeRequest,
    ) -> Result<RangeResponse, ConnectError> {
        self.range_routed(request, None).await
    }

    pub(crate) async fn range_routed(
        &self,
        request: RangeRequest,
        hint: Option<crate::directory::RouteHint>,
    ) -> Result<RangeResponse, ConnectError> {
        let keys = key_range(&request.key, &request.range_end)?;
        let range = self.ranges.for_span(&keys)?;
        self.ranges.check_route(range, hint)?;
        if request.revision == 0 {
            range.runtime.read_index().await?;
        }
        let state = range.state.read().await;
        let at = state.readable(request.revision)?;
        let store = state.read_store();
        let pin = store.pin(at).map_err(storage_error)?;
        drop(state);
        let revision = if request.revision == 0 { at } else { request.revision };
        let page = read_page(&pin, &keys, &request).await?;
        let count = Snapshot::count(&pin, &keys).await.map_err(storage_error)?;
        Ok(range_response(revision, page, count, request.keys_only, request.count_only))
    }

    pub(crate) async fn compact_below(
        &self,
        request: CompactRequest,
    ) -> Result<CompactResponse, ConnectError> {
        let range = self.ranges.select(request.range_id)?;
        range.state.read().await.readable(request.revision)?;
        match range.runtime.propose(KvCommand::Compact { below: request.revision }).await? {
            KvApplyResult::Compact(response) => Ok(response),
            _ => Err(ConnectError::internal("Raft compact command mismatch")),
        }
    }
}

async fn read_page(
    pin: &impl Snapshot,
    keys: &KeyRange,
    request: &RangeRequest,
) -> Result<Page, ConnectError> {
    if request.count_only {
        return Ok(Page::default());
    }
    pin.scan(keys, page_limit(request.limit)).await.map_err(storage_error)
}

impl KvState {
    /// The store revision that serves a read at `revision`, zero meaning the latest.
    pub(crate) fn readable(&self, revision: LogIndex) -> Result<LogIndex, ConnectError> {
        if revision > self.applied {
            return Err(ConnectError::out_of_range(format!(
                "revision {revision} is ahead of applied {}",
                self.applied
            )));
        }
        let latest = self.read_store().applied();
        Ok(if revision == 0 { latest } else { revision.min(latest) })
    }

    /// Discard history below `below`, or below the store's revision when
    /// that is lower, since no write separates the two.
    pub(crate) fn apply_compact(
        &mut self,
        below: LogIndex,
        engine: Option<&mut Engine>,
    ) -> Result<KvApplyResult, ConnectError> {
        let store = self.read_store();
        let below = below.min(store.applied());
        match engine {
            Some(engine) => engine.compact(below).map_err(storage_error)?,
            None => self.store.compact(below).map_err(version_error)?,
        }
        Ok(KvApplyResult::Compact(CompactResponse {
            revision: store.watermark(),
            ..Default::default()
        }))
    }
}
