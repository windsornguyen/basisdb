//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Change events rebuilt from stored versions.
//!
//! A put's event carries the record a read at its revision sees, so blind
//! versions fold here, not in the applier. A range tombstone at `t` emits a
//! delete for each key it hid that was live at `t - 1`, the events the
//! in-memory store writes one tombstone each for.

use std::collections::BTreeMap;

use basisdb_mvcc::Event;

use crate::Revision;
use crate::codec::Stored;
use crate::error::Error;
use crate::read::{Merged, View};
use crate::span::Span;

/// Every event in `span` at revisions `start..=through`, in revision order,
/// then key order.
pub(crate) async fn collect(
    view: &View,
    span: &Span,
    start: Revision,
    through: Revision,
) -> Result<Vec<Event>, Error> {
    let mut events = Vec::new();
    let mut merged = Merged::new(view, span, through);
    while let Some((user_key, versions)) = merged.next_key().await? {
        for found in versions.iter().filter(|found| found.revision >= start) {
            let record = match found.stored {
                Stored::Tombstone => None,
                _ => view.get(&user_key, found.revision).await?.map(|kv| kv.record),
            };
            events.push(Event { key: user_key.clone(), revision: found.revision, record });
        }
    }
    for (revision, spans) in range_deletes(view, span, start, through) {
        let mut deleted = std::collections::BTreeSet::new();
        for deleted_span in spans {
            let page = view.scan(&deleted_span, revision - 1, usize::MAX).await?;
            deleted.extend(page.kvs.into_iter().map(|kv| kv.key));
        }
        events.extend(deleted.into_iter().map(|key| Event { key, revision, record: None }));
    }
    events.sort_by(|a, b| (a.revision, &a.key).cmp(&(b.revision, &b.key)));
    // A key one transaction deletes alone and inside a span is deleted once.
    events.dedup();
    Ok(events)
}

/// The spans each range tombstone in the window deleted, clipped to `span`.
fn range_deletes(
    view: &View,
    span: &Span,
    start: Revision,
    through: Revision,
) -> BTreeMap<Revision, Vec<Span>> {
    let mut deletes: BTreeMap<Revision, Vec<Span>> = BTreeMap::new();
    let sources = std::iter::once(view.memtable.tombstones())
        .chain(view.runs.iter().map(|run| run.fragments.clone()));
    for fragments in sources {
        for (deleted, revision) in fragments.tombstones() {
            let clipped = deleted.intersect(span);
            if (start..=through).contains(&revision) && !clipped.is_empty() {
                deletes.entry(revision).or_default().push(clipped);
            }
        }
    }
    deletes
}
