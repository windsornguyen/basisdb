//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Merging adjacent runs into one, as `spec/14-storage.md` (Blind Deltas,
//! Range Tombstones, Garbage Collection) and `spec/01-mvcc.md` (Garbage
//! Collection) describe.
//!
//! A compaction merges a window of adjacent runs at watermark `w`. The runs
//! older than the window decide whether the window holds a key's base:
//! when none of them can hold the key, its versions in the window are all
//! of its versions.

use std::sync::Arc;

use basisdb_mvcc::Record;

use crate::Revision;
use crate::codec::Stored;
use crate::error::{Corruption, Error};
use crate::fold::{Version, combine, step};
use crate::fragments::{Fragments, find_newest};
use crate::key;
use crate::read::Merged;
use crate::run::Run;

/// A window merges once it spans this many runs.
const MERGE_WIDTH: usize = 4;
/// Past this many runs, the newest ones merge whatever their sizes.
const MAX_RUNS: usize = 12;
/// A run joins the window while it is at most this many times the bytes of
/// the newer runs already in it.
const SIZE_RATIO: u64 = 2;

/// The window a size-tiered policy merges next, from the runs' sizes newest
/// first: the newest runs while each is at most `SIZE_RATIO` times their
/// sum so far, so every byte is rewritten a logarithmic number of times.
pub(crate) fn pick_tiered(sizes: &[u64]) -> Option<std::ops::Range<usize>> {
    let mut total = *sizes.first()?;
    let mut end = 1;
    while end < sizes.len() && sizes[end] <= total.saturating_mul(SIZE_RATIO) {
        total += sizes[end];
        end += 1;
    }
    if end >= MERGE_WIDTH {
        return Some(0..end);
    }
    (sizes.len() > MAX_RUNS).then_some(0..end.max(2))
}

/// True when some run in `runs` may hold a version of `user_key`.
pub(crate) async fn probe(runs: &[Arc<Run>], user_key: &[u8]) -> Result<bool, Error> {
    for run in runs {
        if run.may_hold(user_key).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What the window's runs say about one key.
struct KeyContext<'a> {
    /// Revisions of the window's range tombstones covering the key, newest first.
    stack: &'a [Revision],
    watermark: Revision,
    /// No older run can hold a version of the key.
    complete: bool,
}

/// The window's range tombstones, cut into fragments.
pub(crate) async fn fragment_window(window: &[Arc<Run>]) -> Result<Fragments, Error> {
    let mut tombstones = Vec::new();
    for run in window {
        tombstones.extend(run.fragments().await?.list());
    }
    Ok(Fragments::build(tombstones))
}

/// The runs of the window a compaction must read: a run goes whole, unread,
/// when range tombstones at or below the watermark and newer than all of it
/// cover its key bounds.
pub(crate) fn select_unhidden(
    window: &[Arc<Run>],
    fragments: &Fragments,
    watermark: Revision,
) -> Vec<Arc<Run>> {
    let hidden = |run: &Arc<Run>| fragments.hides(&run.file.keys, run.file.timestamps.1, watermark);
    window.iter().filter(|run| !hidden(run)).cloned().collect()
}

/// The tombstones the output keeps: every one above the watermark, and the
/// newest at or below it while an older run overlaps its span.
pub(crate) fn trim_fragments(
    fragments: &Fragments,
    older: &[Arc<Run>],
    watermark: Revision,
) -> Fragments {
    fragments.retain(|fragment| {
        let mut stack: Vec<Revision> =
            fragment.stack.iter().copied().filter(|revision| *revision > watermark).collect();
        let anchor = find_newest(&fragment.stack, watermark);
        if anchor > 0 && older.iter().any(|run| run.file.keys.overlaps(&fragment.span)) {
            stack.push(anchor);
        }
        stack
    })
}

/// Stream the merged output of `inputs` into `emit`, one key at a time.
pub(crate) async fn merge(
    inputs: &[Arc<Run>],
    older: &[Arc<Run>],
    fragments: &Fragments,
    watermark: Revision,
    mut emit: impl AsyncFnMut(Vec<u8>, Vec<u8>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut merged = Merged::sequential(inputs);
    while let Some((user_key, versions)) = merged.next_key().await? {
        let stack = fragments.find(&user_key).map_or(&[][..], |fragment| &fragment.stack[..]);
        let complete = !probe(older, &user_key).await?;
        let context = KeyContext { stack, watermark, complete };
        let output = resolve(versions, &context).map_err(|reason| {
            Error::corrupt(inputs.first().map_or("", |run| run.file.location.as_str()), reason)
        })?;
        for version in output {
            let stored = key::encode(&user_key, version.revision, version.stored.kind());
            emit(stored, version.stored.encode()).await?;
        }
    }
    Ok(())
}

/// A known record below a version, `None` inside for an absent key, or
/// unknown when the window lacks the key's base.
type Below = Option<Option<Record>>;

/// One key's output versions, newest first, from its versions in the
/// window, newest first.
fn resolve(versions: Vec<Version>, context: &KeyContext<'_>) -> Result<Vec<Version>, Corruption> {
    let hidden = find_newest(context.stack, context.watermark);
    let versions: Vec<Version> = versions.into_iter().filter(|v| v.revision >= hidden).collect();
    let known = fold_known(&versions, context, hidden)?;
    let anchor = versions.iter().position(|v| v.revision <= context.watermark);
    let above = anchor.unwrap_or(versions.len());
    let mut output: Vec<Version> =
        versions[..above].iter().zip(&known[..above]).map(|(v, k)| make_exact(v, k)).collect();
    if let Some(anchor) = anchor {
        match &known[anchor] {
            Some(Some(_)) => output.push(make_exact(&versions[anchor], &known[anchor])),
            // Elision: a tombstone at or below the watermark goes with every
            // version beneath it once the window holds all of them.
            Some(None) if context.complete => {}
            Some(None) => output.push(versions[anchor].clone()),
            None => output.extend(fold_deltas(&versions[anchor..])),
        }
    }
    // Elision: a tombstone with no older version anywhere hides nothing.
    while context.complete && output.last().is_some_and(|v| v.stored == Stored::Tombstone) {
        output.pop();
    }
    Ok(output)
}

/// The record each version leaves, where the window determines it.
fn fold_known(
    versions: &[Version],
    context: &KeyContext<'_>,
    hidden: Revision,
) -> Result<Vec<Below>, Corruption> {
    let mut below: Below = (hidden > 0 || context.complete).then_some(None);
    let mut previous = 0;
    let mut known = Vec::with_capacity(versions.len());
    for version in versions.iter().rev() {
        // A range tombstone between two versions resets the key, as a tombstone does.
        if context.stack.iter().any(|t| previous < *t && *t < version.revision) {
            below = Some(None);
        }
        below = match below {
            Some(record) => Some(step(record, version)?),
            None if version.stored.is_base() => Some(step(None, version)?),
            None => None,
        };
        known.push(below.clone());
        previous = version.revision;
    }
    known.reverse();
    Ok(known)
}

/// The version with exact metadata when its record is known.
fn make_exact(version: &Version, known: &Below) -> Version {
    match known {
        Some(Some(record)) => Version {
            revision: version.revision,
            stored: Stored::Value {
                exact: Some((record.create_revision, record.version)),
                value: record.value.clone(),
            },
        },
        _ => version.clone(),
    }
}

/// Versions at or below the watermark whose base lies in older runs:
/// adjacent matching deltas fold into one, and each group's oldest member
/// stays so the key's creating revision survives.
fn fold_deltas(versions: &[Version]) -> Vec<Version> {
    let mut output = Vec::with_capacity(versions.len());
    let mut index = 0;
    while index < versions.len() {
        let mut end = index + 1;
        let mut folded = versions[index].stored.clone();
        while end + 1 < versions.len() {
            let Some(next) = combine(&folded, &versions[end].stored) else { break };
            if combine(&versions[end].stored, &versions[end + 1].stored).is_none() {
                break;
            }
            folded = next;
            end += 1;
        }
        output.push(Version { revision: versions[index].revision, stored: folded });
        index = end;
    }
    output
}
