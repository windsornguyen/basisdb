//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Bounded, ordered metadata pages over the committed KV state.

use basisdb_proto::generated::basisdb::kv::v1::{
    HeadResponse, ListNamespacesResponse, ListResponse, Namespace,
};
use std::collections::BTreeMap;
use std::ops::Bound;

use basisdb_mvcc::KeyRange;
use basisdb_storage::Snapshot;

use connectrpc::ConnectError;

use crate::command::storage_error;
use crate::v1::{
    KvName, KvRecord, MAX_KEY_BYTES, MAX_NAMESPACE_BYTES, body_len, namespace_key, prefix_range,
};

pub(crate) fn page_limit(limit: u32) -> Result<usize, ConnectError> {
    match limit {
        0 => Ok(50),
        1..=100 => usize::try_from(limit)
            .map_err(|_| ConnectError::invalid_argument("page limit is not representable")),
        _ => Err(ConnectError::invalid_argument("page limit must not exceed 100")),
    }
}

pub(crate) fn validate_namespace_cursor(cursor: &str) -> Result<(), ConnectError> {
    if cursor.len() > MAX_NAMESPACE_BYTES {
        return Err(ConnectError::invalid_argument("namespace cursor exceeds 255-byte limit"));
    }
    Ok(())
}

pub(crate) fn validate_list(
    namespace: &str,
    prefix: &str,
    start_after: &str,
) -> Result<(), ConnectError> {
    if namespace.is_empty() || namespace.len() > MAX_NAMESPACE_BYTES {
        return Err(ConnectError::invalid_argument("namespace must contain 1 to 255 bytes"));
    }
    if prefix.len() > MAX_KEY_BYTES || start_after.len() > MAX_KEY_BYTES {
        return Err(ConnectError::invalid_argument("prefix and cursor must not exceed 1024 bytes"));
    }
    Ok(())
}

/// Namespaces after `start_after`, with their key counts. Store keys with no
/// v1 name belong to no namespace.
pub(crate) async fn namespaces(
    pin: &impl Snapshot,
    start_after: &str,
    limit: usize,
) -> Result<ListNamespacesResponse, ConnectError> {
    // Every key of a later namespace sorts at or after `start_after` then byte 1,
    // and every key of `start_after` itself before it.
    let mut from = match start_after {
        "" => Bound::Unbounded,
        after => Bound::Included([after.as_bytes(), &[1]].concat()),
    };
    let mut page: Vec<Namespace> = Vec::new();
    let mut next_start_after = String::new();
    while let Some(first) =
        pin.scan(&(from.clone(), Bound::Unbounded), 1).await.map_err(storage_error)?.kvs.pop()
    {
        let Some(name) = KvName::from_store_key(&first.key) else {
            from = Bound::Excluded(first.key);
            continue;
        };
        if page.len() == limit {
            next_start_after.clone_from(&page[limit - 1].name);
            break;
        }
        let keys = prefix_range(namespace_key(&name.namespace, ""));
        from = keys.1.clone();
        page.push(Namespace {
            key_count: usize_to_u64(pin.count(&keys).await.map_err(storage_error)?)?,
            name: name.namespace,
            ..Default::default()
        });
        if from == Bound::Unbounded {
            break;
        }
    }
    Ok(ListNamespacesResponse { namespaces: page, next_start_after, ..Default::default() })
}

/// Merge each range's page of namespaces into one. A namespace whose keys
/// span ranges appears in several pages, so its counts add. Every name kept
/// sorts before the last name of any page that was cut short, so each kept
/// namespace is counted in full.
pub(crate) fn merge_namespaces(
    pages: Vec<ListNamespacesResponse>,
    limit: usize,
) -> ListNamespacesResponse {
    let more = pages.iter().any(|page| !page.next_start_after.is_empty());
    let mut merged: BTreeMap<String, u64> = BTreeMap::new();
    for namespace in pages.into_iter().flat_map(|page| page.namespaces) {
        *merged.entry(namespace.name).or_default() += namespace.key_count;
    }
    let cut = more || merged.len() > limit;
    let namespaces: Vec<Namespace> = merged
        .into_iter()
        .take(limit)
        .map(|(name, key_count)| Namespace { name, key_count, ..Default::default() })
        .collect();
    let next_start_after = match namespaces.last() {
        Some(last) if cut => last.name.clone(),
        _ => String::new(),
    };
    ListNamespacesResponse { namespaces, next_start_after, ..Default::default() }
}

/// The store keys a listing of `namespace` under `prefix` reads.
pub(crate) fn list_range(namespace: &str, prefix: &str) -> KeyRange {
    prefix_range(namespace_key(namespace, prefix))
}

pub(crate) async fn entries(
    pin: &impl Snapshot,
    namespace: &str,
    prefix: &str,
    start_after: &str,
    limit: usize,
) -> Result<ListResponse, ConnectError> {
    let (start, end) = prefix_range(namespace_key(namespace, prefix));
    let start = if start_after >= prefix && !start_after.is_empty() {
        Bound::Excluded(namespace_key(namespace, start_after))
    } else {
        start
    };
    let found = pin.scan(&(start, end), limit).await.map_err(storage_error)?;
    let mut page: Vec<HeadResponse> = Vec::new();
    for kv in found.kvs {
        let Some(name) = KvName::from_store_key(&kv.key) else { continue };
        let record = KvRecord::new(kv)?;
        page.push(HeadResponse {
            namespace: name.namespace,
            key: name.key,
            etag: record.etag,
            generation: record.generation,
            size: body_len(&record.body)?,
            ..Default::default()
        });
    }
    let next_start_after = match page.last() {
        Some(last) if found.more => last.key.clone(),
        _ => String::new(),
    };
    Ok(ListResponse { entries: page, next_start_after, ..Default::default() })
}

fn usize_to_u64(value: usize) -> Result<u64, ConnectError> {
    u64::try_from(value)
        .map_err(|_| ConnectError::resource_exhausted("namespace key count overflow"))
}

#[cfg(test)]
mod tests {
    use basisdb_mvcc::{Events, Op, Store, Txn, Value};

    use super::*;

    fn fixture() -> Store {
        let store = Store::new();
        let mut version = 0;
        for namespace in ["alpha", "beta", "gamma"] {
            for key in ["user/2", "user/1", "config", "user/3"] {
                version += 1;
                let key = KvName::new(namespace, key).unwrap().store_key();
                let put = Op::Put { key, value: Value::Bytes(vec![42; 4]) };
                store
                    .apply(version, Txn { success: vec![put], ..Txn::default() }, Events::Skip)
                    .unwrap();
            }
        }
        store
    }

    #[tokio::test]
    async fn invariant_pages_partition_matching_keys_without_value_bodies() {
        let store = fixture();
        let pin = store.pin(store.applied()).unwrap();
        let first = entries(&pin, "beta", "user/", "", 2).await.unwrap();
        assert_eq!(
            first.entries.iter().map(|row| row.key.as_str()).collect::<Vec<_>>(),
            ["user/1", "user/2"]
        );
        assert_eq!(first.next_start_after, "user/2");
        assert!(first.entries.iter().all(|row| row.namespace == "beta" && row.size == 4));
        let second = entries(&pin, "beta", "user/", &first.next_start_after, 2).await.unwrap();
        assert_eq!(second.entries.len(), 1);
        assert_eq!(second.entries[0].key, "user/3");
        assert_eq!(second.next_start_after, "");
        assert_eq!(entries(&pin, "beta", "user/", "zzz", 2).await.unwrap().entries, Vec::new());
    }

    #[tokio::test]
    async fn invariant_namespace_pages_count_complete_namespaces() {
        let store = fixture();
        let pin = store.pin(store.applied()).unwrap();
        let first = namespaces(&pin, "", 2).await.unwrap();
        assert_eq!(
            first.namespaces.iter().map(|ns| ns.name.as_str()).collect::<Vec<_>>(),
            ["alpha", "beta"]
        );
        assert!(first.namespaces.iter().all(|ns| ns.key_count == 4));
        let second = namespaces(&pin, &first.next_start_after, 2).await.unwrap();
        assert_eq!(second.namespaces[0].name, "gamma");
        assert_eq!(second.next_start_after, "");
        assert_eq!(namespaces(&pin, "zzz", 2).await.unwrap().namespaces, Vec::new());
    }

    #[test]
    fn invariant_unbounded_requests_are_rejected() {
        assert_eq!(page_limit(0).unwrap(), 50);
        assert!(page_limit(101).is_err());
        assert!(validate_list("", "", "").is_err());
        assert!(validate_list("a", &"x".repeat(MAX_KEY_BYTES + 1), "").is_err());
        assert!(validate_namespace_cursor(&"x".repeat(MAX_NAMESPACE_BYTES + 1)).is_err());
    }
}
