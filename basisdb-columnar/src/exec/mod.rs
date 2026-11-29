//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The vectorized executor: plans over segments, in parallel.
//!
//! Each segment binds the plan to its columns, then runs in morsels of
//! `MORSEL_ROWS` rows on rayon. A morsel evaluates its filter with Arrow
//! kernels, then groups the selected rows in a hash map whose keys borrow
//! from the segment. Morsel maps merge within the segment, become owned, and
//! merge across segments.

mod bind;
mod group;

use std::ops::Range;

use ahash::RandomState;
use arrow_array::Array;
use arrow_schema::ArrowError;
use hashbrown::HashMap;
use rayon::prelude::*;

use crate::output::{Group, finish};
use crate::plan::{Agg, Plan, PlanError, Table};
use crate::segment::{ScalarType, Segment};
use bind::{Bound, Want, bind, boolean, int, string_dictionary};
use group::{Acc, Input, KeyPart, OwnedPart, Reader, distinct_hasher, own};

/// Rows per morsel, the unit of parallel work within a segment.
pub const MORSEL_ROWS: usize = 1 << 16;

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error(transparent)]
    Arrow(#[from] ArrowError),
}

type Groups<K> = HashMap<Vec<K>, Vec<Acc>>;

/// Runs `plan` over `segments`.
pub fn execute(plan: &Plan, segments: &[Segment]) -> Result<Table, ExecError> {
    plan.validate()?;
    let hasher = distinct_hasher();
    let mut groups = segments
        .par_iter()
        .map(|segment| execute_segment(plan, segment, &hasher))
        .try_reduce(Groups::new, |a, b| Ok(merge(a, b)))?;
    if plan.group_by.is_empty() && groups.is_empty() {
        groups.insert(Vec::new(), new_states(plan));
    }
    let groups = groups
        .into_iter()
        .map(|(keys, states)| Group {
            keys: keys.into_iter().map(OwnedPart::into_scalar).collect(),
            aggs: states.into_iter().map(Acc::finish).collect(),
        })
        .collect();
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

fn merge<K: Eq + std::hash::Hash>(mut a: Groups<K>, mut b: Groups<K>) -> Groups<K> {
    if a.len() < b.len() {
        std::mem::swap(&mut a, &mut b);
    }
    for (key, states) in b {
        match a.get_mut(&key) {
            Some(existing) => existing.iter_mut().zip(states).for_each(|(a, b)| a.merge(b)),
            None => {
                a.insert(key, states);
            }
        }
    }
    a
}

/// The plan bound to one segment.
struct SegmentPlan<'a> {
    plan: &'a Plan,
    filter: Option<Bound<'a>>,
    group_by: Vec<Bound<'a>>,
    aggs: Vec<BoundAgg<'a>>,
}

enum BoundAgg<'a> {
    CountStar,
    Distinct(Bound<'a>),
    Min(Bound<'a>),
    Max(Bound<'a>),
}

fn execute_segment(
    plan: &Plan,
    segment: &Segment,
    hasher: &RandomState,
) -> Result<Groups<OwnedPart>, ExecError> {
    let bound = SegmentPlan {
        plan,
        filter: plan
            .filter
            .as_ref()
            .map(|filter| bind(filter, segment, Want::Type(ScalarType::Bool))),
        group_by: plan.group_by.iter().map(|expr| bind(expr, segment, Want::Any)).collect(),
        aggs: plan
            .aggs
            .iter()
            .map(|agg| match agg {
                Agg::CountStar => BoundAgg::CountStar,
                Agg::CountDistinct(expr) => BoundAgg::Distinct(bind(expr, segment, Want::Any)),
                Agg::Min(expr) => BoundAgg::Min(bind(expr, segment, Want::Type(ScalarType::Int))),
                Agg::Max(expr) => BoundAgg::Max(bind(expr, segment, Want::Type(ScalarType::Int))),
            })
            .collect(),
    };
    let morsels: Vec<Range<usize>> = (0..segment.rows())
        .step_by(MORSEL_ROWS)
        .map(|start| start..segment.rows().min(start + MORSEL_ROWS))
        .collect();
    let dictionaries: Vec<_> = bound.group_by.iter().map(string_dictionary).collect();
    let groups = morsels
        .into_par_iter()
        .map(|rows| bound.run(&rows, hasher))
        .try_reduce(Groups::new, |a, b| Ok(merge(a, b)))?;
    Ok(groups
        .into_iter()
        .map(|(keys, states)| {
            let keys = keys
                .into_iter()
                .zip(&dictionaries)
                .map(|(part, dictionary)| own(part, *dictionary));
            (keys.collect(), states)
        })
        .collect())
}

impl<'a> SegmentPlan<'a> {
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
