//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Ordered descriptors for the user keyspace. Range zero owns the directory.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Unbounded};

use axum::http::HeaderMap;
use basisdb_proto::generated::basisdb::kv::v1::{RangeDescriptor, RangeMismatch};
use connectrpc::{ConnectError, ErrorDetail};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::range::{RangeId, Span};

pub(crate) const META_PREFIX: &[u8] = b"meta/";

/// A stable range identity and the ownership generation advertised to clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Descriptor {
    pub(crate) id: RangeId,
    pub(crate) generation: u64,
    pub(crate) span: Span,
}

/// A caller's cached route, carried as `basisdb-range: id/generation`.
#[derive(Clone, Copy)]
pub(crate) struct RouteHint {
    id: RangeId,
    generation: u64,
}

impl RouteHint {
    pub(crate) fn parse(headers: &HeaderMap) -> Result<Option<Self>, ConnectError> {
        let Some(value) = headers.get("basisdb-range") else { return Ok(None) };
        let invalid = || ConnectError::invalid_argument("basisdb-range requires id/generation");
        let (id, generation) =
            value.to_str().map_err(|_| invalid())?.split_once('/').ok_or_else(invalid)?;
        let id = id.parse::<u64>().map_err(|_| invalid())?;
        let generation = generation.parse::<u64>().map_err(|_| invalid())?;
        if id == 0 || generation == 0 {
            return Err(invalid());
        }
        Ok(Some(Self { id: RangeId(id), generation }))
    }

    pub(crate) fn check(self, current: &Descriptor) -> Result<(), ConnectError> {
        if self.id == current.id && self.generation == current.generation {
            return Ok(());
        }
        let detail = RangeMismatch {
            current: RangeDescriptor {
                range_id: current.id.0,
                start_key: current.span.start.clone(),
                end_key: current.span.end.clone().unwrap_or_default(),
                generation: current.generation,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        let mut error = ErrorDetail::from_message("basisdb.kv.v1.RangeMismatch", &detail);
        error.debug = serde_json::to_value(&detail).ok();
        Err(ConnectError::failed_precondition("range_mismatch").with_detail(error))
    }
}

/// The key of a descriptor preserves byte order, with the unbounded end last.
pub(crate) fn descriptor_key(end: Option<&[u8]>) -> Vec<u8> {
    let mut key = META_PREFIX.to_vec();
    match end {
        Some(end) => {
            key.push(0);
            key.extend_from_slice(end);
        }
        None => key.push(1),
    }
    key
}

#[derive(Debug, Error)]
pub(crate) enum DirectoryError {
    #[error("range descriptors do not cover the user keyspace exactly once")]
    Coverage,
    #[error("range descriptors require unique nonzero IDs and nonzero generations")]
    Identity,
}

/// A complete snapshot of the directory, indexed by exclusive end key.
#[derive(Clone)]
pub(crate) struct Directory {
    by_end: BTreeMap<Vec<u8>, Descriptor>,
}

impl Directory {
    pub(crate) fn new(
        descriptors: impl IntoIterator<Item = Descriptor>,
    ) -> Result<Self, DirectoryError> {
        let mut ids = BTreeSet::new();
        let mut by_end = BTreeMap::new();
        for descriptor in descriptors {
            if descriptor.id.0 == 0 || descriptor.generation == 0 || !ids.insert(descriptor.id) {
                return Err(DirectoryError::Identity);
            }
            let key = descriptor_key(descriptor.span.end.as_deref());
            if by_end.insert(key, descriptor).is_some() {
                return Err(DirectoryError::Coverage);
            }
        }
        let mut expected = Some([].as_slice());
        for descriptor in by_end.values() {
            let span = &descriptor.span;
            if expected != Some(span.start.as_slice())
                || span.end.as_ref().is_some_and(|end| *end <= span.start)
            {
                return Err(DirectoryError::Coverage);
            }
            expected = span.end.as_deref();
        }
        if expected.is_some() {
            return Err(DirectoryError::Coverage);
        }
        Ok(Self { by_end })
    }

    pub(crate) fn descriptors(&self) -> impl Iterator<Item = &Descriptor> {
        self.by_end.values()
    }

    /// A key at a split belongs to the range starting there.
    pub(crate) fn lookup(&self, key: &[u8]) -> Option<&Descriptor> {
        self.by_end.range((Excluded(descriptor_key(Some(key))), Unbounded)).next().map(|(_, d)| d)
    }
}

#[cfg(test)]
mod tests {
    use hegel::{TestCase, generators as gs};

    use super::*;

    fn descriptor(id: u64, start: &[u8], end: Option<&[u8]>) -> Descriptor {
        Descriptor {
            id: RangeId(id),
            generation: 1,
            span: Span { start: start.into(), end: end.map(Into::into) },
        }
    }

    #[hegel::test]
    fn directory_agrees_with_linear_search_at_binary_boundaries(tc: TestCase) {
        let count = tc.draw(gs::integers::<u8>().min_value(1).max_value(12));
        let mut splits = BTreeSet::new();
        for _ in 0..count {
            let first = tc.draw(gs::integers::<u8>());
            let second = tc.draw(gs::integers::<u8>());
            splits.insert(vec![first]);
            splits.insert(vec![first, second]);
        }
        let mut ordered = vec![vec![]];
        ordered.extend(splits);
        let descriptors = ordered.iter().enumerate().map(|(i, start)| {
            descriptor(i as u64 + 1, start, ordered.get(i + 1).map(Vec::as_slice))
        });
        let map = Directory::new(descriptors.rev()).unwrap();
        for key in ordered.iter().chain([vec![0], vec![255, 255, 255]].iter()) {
            let expected = ordered.iter().rposition(|start| start <= key).unwrap() as u64 + 1;
            assert_eq!(map.lookup(key).unwrap().id, RangeId(expected));
        }
    }

    #[hegel::test]
    fn stale_cache_cannot_route_a_key_to_its_previous_owner(tc: TestCase) {
        let split = tc.draw(gs::integers::<u8>().min_value(1));
        let key = [tc.draw(gs::integers::<u8>())];
        let before = Directory::new([descriptor(1, b"", None)]).unwrap();
        let after = Directory::new([
            Descriptor { generation: 2, ..descriptor(1, b"", Some(&[split])) },
            descriptor(2, &[split], None),
        ])
        .unwrap();
        let authoritative = after.lookup(&key).unwrap();
        assert_eq!(authoritative.id, RangeId(if key[0] < split { 1 } else { 2 }));

        let stale = tc.draw(gs::booleans());
        let cached = if stale { before.lookup(&key).unwrap() } else { authoritative };
        let hint = RouteHint { id: cached.id, generation: cached.generation };
        assert_eq!(hint.check(authoritative).is_err(), stale);
    }

    #[test]
    fn rejects_incomplete_and_ambiguous_directories() {
        let first = descriptor(1, b"", Some(b"m"));
        let last = descriptor(2, b"m", None);
        assert!(Directory::new([first.clone(), last.clone()]).is_ok());
        assert!(Directory::new([first.clone()]).is_err());
        assert!(Directory::new([last.clone()]).is_err());
        assert!(Directory::new([first.clone(), descriptor(2, b"n", None)]).is_err());
        assert!(Directory::new([first.clone(), descriptor(2, b"a", None)]).is_err());
        assert!(Directory::new([first.clone(), descriptor(1, b"m", None)]).is_err());
        assert!(Directory::new([first, Descriptor { generation: 0, ..last }]).is_err());
    }
}
