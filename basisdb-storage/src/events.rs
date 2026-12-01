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
use crate::fragments::Fragments;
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
    for (revision, spans) in collect_range_deletes(view, span, start, through).await? {
        let mut deleted = std::collections::BTreeSet::new();
        for deleted_span in spans {
            let before = revision - 1;
            let mut visible = Merged::new(view, &deleted_span, before);
            while let Some(kv) = view.next_visible(&mut visible, before).await? {
                deleted.insert(kv.key);
            }
        }
        events.extend(deleted.into_iter().map(|key| Event { key, revision, record: None }));
    }
    events.sort_by(|a, b| (a.revision, &a.key).cmp(&(b.revision, &b.key)));
    // A key one transaction deletes alone and inside a span is deleted once.
    events.dedup();
    Ok(events)
}

/// The spans each range tombstone in the window deleted, clipped to `span`.
async fn collect_range_deletes(
    view: &View,
    span: &Span,
    start: Revision,
    through: Revision,
) -> Result<BTreeMap<Revision, Vec<Span>>, Error> {
    let mut sources: Vec<Fragments> =
        view.memtables.iter().map(|memtable| memtable.copy_tombstones()).collect();
    for run in &view.runs {
        let (oldest, newest) = run.file.timestamps;
        if run.file.keys.overlaps(span) && oldest <= through && newest >= start {
            sources.push(run.fragments().await?.clone());
        }
    }
    let mut deletes: BTreeMap<Revision, Vec<Span>> = BTreeMap::new();
    for fragments in &sources {
        for (deleted, revision) in fragments.list() {
            let clipped = deleted.intersect(span);
            if (start..=through).contains(&revision) && !clipped.is_empty() {
                deletes.entry(revision).or_default().push(clipped);
            }
        }
    }
    Ok(deletes)
}
