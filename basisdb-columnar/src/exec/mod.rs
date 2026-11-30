//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The vectorized executor: plans over segments, in parallel.
//!
//! Each segment binds the plan to its columns. Every segment's morsels of
//! `MORSEL_ROWS` rows then run on rayon together. A morsel evaluates its
//! filter with Arrow kernels and groups the selected rows in a `GroupTable`,
//! whose keys are bytes in one arena and whose states sit in one flat vector,
//! so a group costs no heap allocation. Its keys then resolve dictionary keys
//! to strings and sort into `PARTITIONS` partitions by the top bits of their
//! hash, `ClickHouse`'s two-level aggregation, so the partitions merge in
//! parallel and no merge runs on one thread. A plan that projects rows
//! instead runs in `project`.

mod bind;
mod group;
mod project;
mod table;
mod topk;

use std::hash::BuildHasher;
use std::ops::Range;
use std::path::Path as FsPath;

use ahash::RandomState;
use arrow_array::{Array, StringArray};
use arrow_schema::ArrowError;
use rayon::prelude::*;

use crate::output::{Group, candidates, finish};
use crate::plan::{Agg, Plan, PlanError, Scalar, Table};
use crate::segment::{ScalarType, Segment};
use crate::store::{self, StoreError};
use bind::{Bound, Want, bind, boolean, int, string_dictionary};
use group::{Acc, Input, Reader, fixed_hasher};
pub use project::MAX_ROWS;
use table::{GroupTable, KeyRef, decode, encode, key_hasher, resolve};

/// Rows per morsel, the unit of parallel work within a segment.
pub const MORSEL_ROWS: usize = 1 << 16;

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error(transparent)]
    Arrow(#[from] ArrowError),
    #[error(
        "The query would return {rows} rows, more than the {MAX_ROWS} a query without \
         aggregation may return. Add LIMIT {MAX_ROWS} or less."
    )]
    TooManyRows { rows: usize },
    #[error("A segment's array column holds text that is not JSON.")]
    Corrupt(#[from] serde_json::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Partitions of the final merge: enough to spread the merge over every
/// thread, few enough that each morsel's partition lists stay cheap.
const PARTITION_BITS: u32 = 8;
const PARTITIONS: usize = 1 << PARTITION_BITS;

/// A morsel's groups: keys resolved and sorted by partition, with the
/// states of group `i` at `states[i * aggs..(i + 1) * aggs]`.
struct Partitioned {
    arena: Vec<u8>,
    keys: Vec<KeyRef>,
    states: Vec<Acc>,
    /// Partition `p` holds groups `bounds[p]..bounds[p + 1]`.
    bounds: Vec<usize>,
}

/// Runs `plan` over `segments`.
pub fn execute(plan: &Plan, segments: &[Segment]) -> Result<Table, ExecError> {
    plan.validate()?;
    if plan.is_projection() {
        return project::execute(plan, segments);
    }
    let hasher = fixed_hasher();
    let bound: Vec<SegmentPlan<'_>> =
        segments.iter().map(|segment| SegmentPlan::bind(plan, segment)).collect();
    let partitioned: Vec<Partitioned> = morsels(&bound, |segment| segment.rows)
        .into_par_iter()
        .map(|(segment, rows)| segment.aggregate(&rows, &hasher))
        .collect::<Result<_, _>>()?;
    Ok(merge(plan, &partitioned))
}

/// Runs `plan` over the table in `dir`, reading only the paths it reads. An
/// aggregation decodes each record batch on the thread that aggregates it.
pub fn execute_table(plan: &Plan, dir: &FsPath) -> Result<Table, ExecError> {
    plan.validate()?;
    let paths = plan.paths();
    if plan.is_projection() {
        return project::execute(plan, &store::read_table(dir, paths.as_deref())?);
    }
    let hasher = fixed_hasher();
    if let Some(bound) = topk::Bound::of(plan)
        && let Some(partitioned) = topk::aggregate(plan, dir, &bound, &hasher)?
    {
        return Ok(merge(plan, &partitioned));
    }
    let partitioned: Vec<Vec<Partitioned>> = store::scan_table(dir, paths.as_deref(), |segment| {
        let bound = SegmentPlan::bind(plan, &segment);
        morsels(std::slice::from_ref(&bound), |segment| segment.rows)
            .into_iter()
            .map(|(segment, rows)| segment.aggregate(&rows, &hasher))
            .collect::<Result<Vec<_>, ExecError>>()
    })?;
    Ok(merge(plan, &partitioned.into_iter().flatten().collect::<Vec<_>>()))
}

/// Merges every morsel's groups into the result.
fn merge(plan: &Plan, partitioned: &[Partitioned]) -> Table {
    let aggs = plan.aggs.len();
    let mut rows: Vec<Vec<Scalar>> = (0..PARTITIONS)
        .into_par_iter()
        .flat_map_iter(|partition| candidates(plan, &merge_partition(partitioned, partition, aggs)))
        .collect();
    if plan.group_by.is_empty() && rows.is_empty() {
        let empty =
            Group { keys: Vec::new(), aggs: new_states(plan).iter().map(Acc::finish).collect() };
        rows = candidates(plan, &[empty]);
    }
    finish(plan, rows)
}

/// Each item's rows cut into morsels, in item then row order.
fn morsels<T>(items: &[T], rows: impl Fn(&T) -> usize) -> Vec<(&T, Range<usize>)> {
    items
        .iter()
        .flat_map(|item| {
            let rows = rows(item);
            (0..rows)
                .step_by(MORSEL_ROWS)
                .map(move |start| (item, start..rows.min(start + MORSEL_ROWS)))
        })
        .collect()
}

/// The rows of a morsel that pass the filter, counted from its start.
fn selected(filter: Option<&Bound<'_>>, rows: &Range<usize>) -> Result<Vec<usize>, ArrowError> {
    let Some(filter) = filter else { return Ok((0..rows.len()).collect()) };
    let mask = boolean(filter, rows)?;
    let keep = match mask.nulls() {
        Some(nulls) => mask.values() & nulls.inner(),
        None => mask.values().clone(),
    };
    Ok(keep.set_indices().collect())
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

/// Merges one partition of every morsel into finished groups.
fn merge_partition(morsels: &[Partitioned], partition: usize, aggs: usize) -> Vec<Group> {
    let mut table = GroupTable::default();
    let mut states: Vec<Acc> = Vec::new();
    for morsel in morsels {
        for index in morsel.bounds[partition]..morsel.bounds[partition + 1] {
            let key = morsel.keys[index];
            let incoming = &morsel.states[index * aggs..(index + 1) * aggs];
            let (group, created) = table.entry(key.bytes(&morsel.arena), key.hash);
            if created {
                states.extend_from_slice(incoming);
            } else {
                let existing = &mut states[group * aggs..(group + 1) * aggs];
                existing.iter_mut().zip(incoming).for_each(|(a, b)| a.merge(b));
            }
        }
    }
    (0..table.len())
        .map(|group| Group {
            keys: decode(table.key(group)),
            aggs: states[group * aggs..(group + 1) * aggs].iter().map(Acc::finish).collect(),
        })
        .collect()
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

    /// Resolves a morsel's keys and sorts its groups by the top bits of
    /// their hash.
    fn partition(&self, table: &GroupTable, mut states: Vec<Acc>) -> Partitioned {
        let hasher = key_hasher();
        let aggs = self.plan.aggs.len();
        let mut arena = Vec::with_capacity(table.arena_len());
        let mut placed: Vec<(usize, KeyRef)> = Vec::with_capacity(table.len());
        for group in 0..table.len() {
            let start = arena.len();
            resolve(table.key(group), &self.dictionaries, &mut arena);
            let key = KeyRef::new(hasher.hash_one(&arena[start..]), start, arena.len() - start);
            let partition = usize::try_from(key.hash >> (u64::BITS - PARTITION_BITS)).unwrap_or(0);
            placed.push((partition, key));
        }
        let mut bounds = vec![0; PARTITIONS + 1];
        for &(partition, _) in &placed {
            bounds[partition + 1] += 1;
        }
        for partition in 0..PARTITIONS {
            bounds[partition + 1] += bounds[partition];
        }
        let mut order = vec![0; placed.len()];
        let mut next = bounds.clone();
        for (group, &(partition, _)) in placed.iter().enumerate() {
            order[next[partition]] = group;
            next[partition] += 1;
        }
        let keys = order.iter().map(|&group| placed[group].1).collect();
        let mut sorted = Vec::with_capacity(states.len());
        for &group in &order {
            let group_states = &mut states[group * aggs..(group + 1) * aggs];
            sorted.extend(
                group_states.iter_mut().map(|state| std::mem::replace(state, Acc::Count(0))),
            );
        }
        Partitioned { arena, keys, states: sorted, bounds }
    }

    /// Groups a morsel's selected rows and partitions the groups.
    fn aggregate(
        &self,
        rows: &Range<usize>,
        hasher: &RandomState,
    ) -> Result<Partitioned, ExecError> {
        let (table, states) = self.run(rows, hasher)?;
        Ok(self.partition(&table, states))
    }

    fn run(
        &self,
        rows: &Range<usize>,
        hasher: &RandomState,
    ) -> Result<(GroupTable, Vec<Acc>), ArrowError> {
        let selected = selected(self.filter.as_ref(), rows)?;
        let keys: Vec<Reader<'a>> =
            self.group_by.iter().map(|bound| Reader::new(bound, rows)).collect::<Result<_, _>>()?;
        let inputs: Vec<Input<'a>> =
            self.aggs.iter().map(|agg| input(agg, rows)).collect::<Result<_, _>>()?;
        let key_hasher = key_hasher();
        let aggs = inputs.len();
        let empty = new_states(self.plan);
        let mut table = GroupTable::default();
        let mut states: Vec<Acc> = Vec::new();
        let mut key = Vec::new();
        for row in selected {
            key.clear();
            for reader in &keys {
                encode(reader.part(row), &mut key);
            }
            let (group, created) = table.entry(&key, key_hasher.hash_one(key.as_slice()));
            if created {
                states.extend_from_slice(&empty);
            }
            let group_states = &mut states[group * aggs..(group + 1) * aggs];
            for (state, input) in group_states.iter_mut().zip(&inputs) {
                state.add(input, row, hasher);
            }
        }
        Ok((table, states))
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
