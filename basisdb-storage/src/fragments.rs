//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Range tombstones cut into non-overlapping fragments
//! (`spec/14-storage.md`, Range Tombstones).

use crate::Revision;
use crate::codec::{Reader, put_bytes, put_varint};
use crate::error::Corruption;
use crate::span::Span;

/// One fragment: its span and the revision of every tombstone covering it,
/// newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fragment {
    pub(crate) span: Span,
    pub(crate) stack: Vec<Revision>,
}

/// Fragments in key order. None overlaps another and no stack is empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Fragments(Vec<Fragment>);

/// A boundary between fragments: a key, or the end of the keyspace.
fn after(end: Option<&Vec<u8>>, key: &[u8]) -> bool {
    end.is_none_or(|end| end.as_slice() > key)
}

impl Fragments {
    /// Cut `tombstones` at every start and end they contain.
    pub(crate) fn build(tombstones: impl IntoIterator<Item = (Span, Revision)>) -> Fragments {
        let tombstones: Vec<(Span, Revision)> =
            tombstones.into_iter().filter(|(span, _)| !span.is_empty()).collect();
        let mut cuts: Vec<Option<Vec<u8>>> = tombstones
            .iter()
            .flat_map(|(span, _)| [Some(span.start.clone()), span.end.clone()])
            .collect();
        // `None` is the end of the keyspace, which sorts after every key.
        cuts.sort_by(|a, b| match (a, b) {
            (Some(a), Some(b)) => a.cmp(b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
        cuts.dedup();
        let mut fragments: Vec<Fragment> = Vec::new();
        for pair in cuts.windows(2) {
            let Some(start) = pair[0].clone() else { break };
            let span = Span { start, end: pair[1].clone() };
            let mut stack: Vec<Revision> = tombstones
                .iter()
                .filter(|(covering, _)| {
                    covering.start <= span.start && after(covering.end.as_ref(), &span.start)
                })
                .map(|(_, revision)| *revision)
                .collect();
            stack.sort_unstable_by(|a, b| b.cmp(a));
            stack.dedup();
            push(&mut fragments, Fragment { span, stack });
        }
        Fragments(fragments)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every tombstone, one per fragment and revision.
    pub(crate) fn list(&self) -> impl Iterator<Item = (Span, Revision)> + '_ {
        self.0.iter().flat_map(|f| f.stack.iter().map(|revision| (f.span.clone(), *revision)))
    }

    pub(crate) fn insert(&mut self, span: Span, revision: Revision) {
        let tombstones = self.list().chain([(span, revision)]).collect::<Vec<_>>();
        *self = Fragments::build(tombstones);
    }

    /// The fragment holding `key`.
    pub(crate) fn find(&self, key: &[u8]) -> Option<&Fragment> {
        let index = self.0.partition_point(|f| f.span.start.as_slice() <= key);
        let fragment = self.0.get(index.checked_sub(1)?)?;
        fragment.span.contains(key).then_some(fragment)
    }

    /// The newest tombstone at or below `at` covering `key`, 0 for none.
    pub(crate) fn cover(&self, key: &[u8], at: Revision) -> Revision {
        self.find(key).map_or(0, |f| find_newest(&f.stack, at))
    }

    /// The smallest span holding every fragment.
    pub(crate) fn measure(&self) -> Option<Span> {
        let first = self.0.first()?;
        let last = self.0.last()?;
        Some(Span { start: first.span.start.clone(), end: last.span.end.clone() })
    }

    pub(crate) fn list_revisions(&self) -> impl Iterator<Item = Revision> + '_ {
        self.0.iter().flat_map(|f| f.stack.iter().copied())
    }

    /// True when every key of `span` lies under a tombstone in
    /// `(above, at]`, so no version at or below `above` there is visible to
    /// any read at or above `at`.
    pub(crate) fn hides(&self, span: &Span, above: Revision, at: Revision) -> bool {
        let mut next = span.start.clone();
        let start = self.0.partition_point(|f| f.span.end.as_ref().is_some_and(|e| *e <= next));
        for fragment in &self.0[start..] {
            if fragment.span.start > next || find_newest(&fragment.stack, at) <= above {
                return false;
            }
            match &fragment.span.end {
                None => return true,
                Some(end) if span.end.as_ref().is_some_and(|stop| stop <= end) => return true,
                Some(end) => next.clone_from(end),
            }
        }
        false
    }

    /// Keep only what `keep` returns for each fragment's stack.
    pub(crate) fn retain(&self, mut keep: impl FnMut(&Fragment) -> Vec<Revision>) -> Fragments {
        let mut fragments = Vec::new();
        for fragment in &self.0 {
            let stack = keep(fragment);
            push(&mut fragments, Fragment { span: fragment.span.clone(), stack });
        }
        Fragments(fragments)
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        put_varint(out, self.0.len() as u64);
        for fragment in &self.0 {
            put_bytes(out, &fragment.span.start);
            match &fragment.span.end {
                Some(end) => {
                    out.push(1);
                    put_bytes(out, end);
                }
                None => out.push(0),
            }
            put_varint(out, fragment.stack.len() as u64);
            fragment
                .stack
                .iter()
                .for_each(|revision| out.extend_from_slice(&revision.to_be_bytes()));
        }
    }

    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Fragments, Corruption> {
        let count = reader.length()?;
        let mut fragments = Vec::with_capacity(count.min(4096));
        for _ in 0..count {
            let start = reader.bytes("fragment start")?.to_vec();
            let end = match reader.byte("fragment end flag")? {
                0 => None,
                1 => Some(reader.bytes("fragment end")?.to_vec()),
                other => return Err(Corruption::Tag { what: "fragment end", found: other }),
            };
            let depth = reader.length()?;
            let stack =
                (0..depth).map(|_| reader.u64("fragment revision")).collect::<Result<_, _>>()?;
            fragments.push(Fragment { span: Span { start, end }, stack });
        }
        Ok(Fragments(fragments))
    }
}

/// The newest revision at or below `at` in a newest-first stack, 0 for none.
pub(crate) fn find_newest(stack: &[Revision], at: Revision) -> Revision {
    stack.iter().copied().find(|revision| *revision <= at).unwrap_or(0)
}

/// Append, dropping empty stacks and merging a neighbor with the same stack.
fn push(fragments: &mut Vec<Fragment>, fragment: Fragment) {
    if fragment.stack.is_empty() {
        return;
    }
    if let Some(last) = fragments.last_mut()
        && last.stack == fragment.stack
        && last.span.end.as_ref() == Some(&fragment.span.start)
    {
        last.span.end = fragment.span.end;
        return;
    }
    fragments.push(fragment);
}
