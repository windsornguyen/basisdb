//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The vectorized executor: plans over segments, in parallel.
//!
//! Each segment binds the plan to its columns. Every segment's morsels of
//! `MORSEL_ROWS` rows then run on rayon together. A morsel evaluates its
//! filter with Arrow kernels and groups the selected rows in a hash map whose
//! keys borrow from the segment. Its groups then become owned and split into
//! `PARTITIONS` partitions by the top bits of their key hash, `ClickHouse`'s
//! two-level aggregation, so the partitions merge in parallel and no merge
//! runs on one thread.

mod bind;
mod group;

use std::ops::Range;

use ahash::RandomState;
use arrow_array::{Array, StringArray};
use arrow_schema::ArrowError;
use hashbrown::{HashMap, HashTable};
use rayon::prelude::*;

use crate::output::{Group, finish};
use crate::plan::{Agg, Plan, PlanError, Table};
use crate::segment::{ScalarType, Segment};
use bind::{Bound, Want, bind, boolean, int, string_dictionary};
use group::{Acc, Input, KeyPart, OwnedPart, Reader, fixed_hasher, own};

/// Rows per morsel, the unit of parallel work within a segment.
pub const MORSEL_ROWS: usize = 1 << 16;

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error(transparent)]
    Arrow(#[from] ArrowError),
}

/// Partitions of the final merge: enough to spread the merge over every
/// thread, few enough that each morsel's partition lists stay cheap.
const PARTITION_BITS: u32 = 8;
const PARTITIONS: usize = 1 << PARTITION_BITS;

type Groups<K> = HashMap<Vec<K>, Vec<Acc>>;

/// One morsel's group, with owned keys and the hash that places it.
struct Entry {
    hash: u64,
    keys: Vec<OwnedPart>,
    states: Vec<Acc>,
}

/// Runs `plan` over `segments`.
pub fn execute(plan: &Plan, segments: &[Segment]) -> Result<Table, ExecError> {
    plan.validate()?;
    let hasher = fixed_hasher();
    let bound: Vec<SegmentPlan<'_>> =
        segments.iter().map(|segment| SegmentPlan::bind(plan, segment)).collect();
    let morsels: Vec<(&SegmentPlan<'_>, Range<usize>)> = bound
        .iter()
        .flat_map(|segment| {
            let rows = segment.rows;
            (0..rows)
                .step_by(MORSEL_ROWS)
                .map(move |start| (segment, start..rows.min(start + MORSEL_ROWS)))
        })
        .collect();
    let partitioned: Vec<Vec<Vec<Entry>>> = morsels
        .into_par_iter()
        .map(|(segment, rows)| {
            segment.run(&rows, &hasher).map(|groups| segment.partition(groups, &hasher))
        })
        .collect::<Result<_, _>>()?;
    let mut by_partition: Vec<Vec<Vec<Entry>>> =
        (0..PARTITIONS).map(|_| Vec::with_capacity(partitioned.len())).collect();
    for morsel in partitioned {
        for (partition, entries) in by_partition.iter_mut().zip(morsel) {
            if !entries.is_empty() {
                partition.push(entries);
            }
        }
    }
    let mut groups: Vec<Group> =
        by_partition.into_par_iter().flat_map_iter(merge_partition).collect();
    if plan.group_by.is_empty() && groups.is_empty() {
        groups.push(Group {
            keys: Vec::new(),
            aggs: new_states(plan).into_iter().map(Acc::finish).collect(),
        });
    }
    Ok(finish(plan, groups))
}

fn new_states(plan: &Plan) -> Vec<Acc> {
    plan.aggs
        .iter()
        .map(|agg| match agg {
            Agg::CountStar => Acc::Count(0),
            Agg::CountDistinct(_) => Acc::Distinct(hashbrown::HashSet::new()),
            Agg::Min(_) => Acc::Min(None),
            Agg::Max(_) => Acc::Max(None),
        })
        .collect()
}

/// Merges every morsel's entries for one partition into finished groups.
fn merge_partition(lists: Vec<Vec<Entry>>) -> impl Iterator<Item = Group> {
    let mut table: HashTable<Entry> = HashTable::new();
    for entry in lists.into_iter().flatten() {
        match table.find_mut(entry.hash, |existing| existing.keys == entry.keys) {
            Some(existing) => {
                existing.states.iter_mut().zip(entry.states).for_each(|(a, b)| a.merge(b));
            }
            None => {
                table.insert_unique(entry.hash, entry, |entry| entry.hash);
            }
        }
    }
    table.into_iter().map(|entry| Group {
        keys: entry.keys.into_iter().map(OwnedPart::into_scalar).collect(),
        aggs: entry.states.into_iter().map(Acc::finish).collect(),
    })
}

/// The plan bound to one segment.
struct SegmentPlan<'a> {
    plan: &'a Plan,
    rows: usize,
    filter: Option<Bound<'a>>,
    group_by: Vec<Bound<'a>>,
    /// Each group expression's dictionary, for turning keys into strings.
    dictionaries: Vec<Option<&'a StringArray>>,
    aggs: Vec<BoundAgg<'a>>,
}

enum BoundAgg<'a> {
    CountStar,
    Distinct(Bound<'a>),
    Min(Bound<'a>),
    Max(Bound<'a>),
}

impl<'a> SegmentPlan<'a> {
    fn bind(plan: &'a Plan, segment: &'a Segment) -> Self {
        let group_by: Vec<Bound<'a>> =
            plan.group_by.iter().map(|expr| bind(expr, segment, Want::Any)).collect();
        Self {
            plan,
            rows: segment.rows(),
            filter: plan
                .filter
                .as_ref()
                .map(|filter| bind(filter, segment, Want::Type(ScalarType::Bool))),
            dictionaries: group_by.iter().map(string_dictionary).collect(),
            group_by,
            aggs: plan
                .aggs
                .iter()
                .map(|agg| match agg {
                    Agg::CountStar => BoundAgg::CountStar,
                    Agg::CountDistinct(expr) => BoundAgg::Distinct(bind(expr, segment, Want::Any)),
                    Agg::Min(expr) => {
                        BoundAgg::Min(bind(expr, segment, Want::Type(ScalarType::Int)))
                    }
                    Agg::Max(expr) => {
                        BoundAgg::Max(bind(expr, segment, Want::Type(ScalarType::Int)))
                    }
                })
                .collect(),
        }
    }

    /// Owns a morsel's keys and splits its groups by the top bits of the key hash.
    fn partition(&self, groups: Groups<KeyPart<'a>>, hasher: &RandomState) -> Vec<Vec<Entry>> {
        let mut partitions: Vec<Vec<Entry>> = (0..PARTITIONS).map(|_| Vec::new()).collect();
        for (keys, states) in groups {
            let keys: Vec<OwnedPart> = keys
                .into_iter()
                .zip(&self.dictionaries)
                .map(|(part, dictionary)| own(part, *dictionary))
                .collect();
            let hash = hasher.hash_one(&keys);
            let partition = usize::try_from(hash >> (u64::BITS - PARTITION_BITS)).unwrap_or(0);
            partitions[partition].push(Entry { hash, keys, states });
        }
        partitions
    }

    fn run(
        &self,
        rows: &Range<usize>,
        hasher: &RandomState,
    ) -> Result<Groups<KeyPart<'a>>, ArrowError> {
        let selected: Vec<usize> = match &self.filter {
            None => (0..rows.len()).collect(),
            Some(filter) => {
                let mask = boolean(filter, rows)?;
                let keep = match mask.nulls() {
                    Some(nulls) => mask.values() & nulls.inner(),
                    None => mask.values().clone(),
                };
                keep.set_indices().collect()
            }
        };
        let keys: Vec<Reader<'a>> =
            self.group_by.iter().map(|bound| Reader::new(bound, rows)).collect::<Result<_, _>>()?;
        let inputs: Vec<Input<'a>> =
            self.aggs.iter().map(|agg| input(agg, rows)).collect::<Result<_, _>>()?;
        let mut groups = Groups::new();
        let mut key = Vec::with_capacity(keys.len());
        for row in selected {
            key.clear();
            key.extend(keys.iter().map(|reader| reader.part(row)));
            let states = groups.entry_ref(key.as_slice()).or_insert_with(|| new_states(self.plan));
            for (state, input) in states.iter_mut().zip(&inputs) {
                state.add(input, row, hasher);
            }
        }
        Ok(groups)
    }
}

fn input<'a>(agg: &BoundAgg<'a>, rows: &Range<usize>) -> Result<Input<'a>, ArrowError> {
    Ok(match agg {
        BoundAgg::CountStar => Input::CountStar,
        BoundAgg::Distinct(bound) => Input::Distinct(Reader::new(bound, rows)?),
        BoundAgg::Min(bound) => Input::Min(int(bound, rows)?),
        BoundAgg::Max(bound) => Input::Max(int(bound, rows)?),
    })
}
