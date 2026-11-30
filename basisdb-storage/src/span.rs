//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Half-open spans of user keys.

use std::ops::Bound;

use basisdb_mvcc::KeyRange;
use serde::{Deserialize, Serialize};

use crate::key;

/// The user keys `[start, end)`. No `end` means every key from `start` on.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Span {
    pub start: Vec<u8>,
    pub end: Option<Vec<u8>>,
}

/// The smallest key greater than `key`.
fn successor(key: &[u8]) -> Vec<u8> {
    let mut next = key.to_vec();
    next.push(0);
    next
}

impl Span {
    pub fn all() -> Span {
        Span { start: Vec::new(), end: None }
    }

    /// The span of exactly the keys `range` contains.
    pub fn of(range: &KeyRange) -> Span {
        let start = match &range.0 {
            Bound::Included(key) => key.clone(),
            Bound::Excluded(key) => successor(key),
            Bound::Unbounded => Vec::new(),
        };
        let end = match &range.1 {
            Bound::Included(key) => Some(successor(key)),
            Bound::Excluded(key) => Some(key.clone()),
            Bound::Unbounded => None,
        };
        Span { start, end }
    }

    /// The span of one key.
    pub fn point(key: &[u8]) -> Span {
        Span { start: key.to_vec(), end: Some(successor(key)) }
    }

    pub fn is_empty(&self) -> bool {
        self.end.as_ref().is_some_and(|end| *end <= self.start)
    }

    pub fn contains(&self, key: &[u8]) -> bool {
        key >= self.start.as_slice() && self.end.as_ref().is_none_or(|end| key < end.as_slice())
    }

    pub fn overlaps(&self, other: &Span) -> bool {
        !self.intersect(other).is_empty()
    }

    #[must_use]
    pub fn intersect(&self, other: &Span) -> Span {
        let start = self.start.clone().max(other.start.clone());
        let end = match (&self.end, &other.end) {
            (Some(a), Some(b)) => Some(a.clone().min(b.clone())),
            (Some(end), None) | (None, Some(end)) => Some(end.clone()),
            (None, None) => None,
        };
        Span { start, end }
    }

    /// The smallest span holding both.
    #[must_use]
    pub fn union(&self, other: &Span) -> Span {
        let start = self.start.clone().min(other.start.clone());
        let end = match (&self.end, &other.end) {
            (Some(a), Some(b)) => Some(a.clone().max(b.clone())),
            _ => None,
        };
        Span { start, end }
    }

    /// True when the span holds exactly one key.
    pub fn is_point(&self) -> bool {
        self.end.as_ref().is_some_and(|end| *end == successor(&self.start))
    }

    /// The stored keys of every version of every key in the span.
    pub fn stored(&self) -> (Vec<u8>, Option<Vec<u8>>) {
        (key::prefix(&self.start), self.end.as_deref().map(key::prefix))
    }
}
