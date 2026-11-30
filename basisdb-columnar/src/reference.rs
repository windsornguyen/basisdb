//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A row-at-a-time interpreter over `serde_json::Value`, the oracle that every
//! other executor must match.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::document;
use crate::output::{Group, candidates, finish, finish_rows};
use crate::plan::{Agg, Expr, Out, Plan, PlanError, Scalar, Table};
use crate::scalar::{and, cast_int, div_int, equal, hour_of_micros, or, sub};

/// A failure to run a plan over NDJSON lines.
#[derive(Debug, thiserror::Error)]
pub enum ReferenceError {
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error("Line {line} is not a JSON document.")]
    Parse {
        line: usize,
        #[source]
        source: serde_json::Error,
    },
}

/// Runs `plan` over NDJSON lines, one document per line.
pub fn execute<I, S>(plan: &Plan, ndjson_lines: I) -> Result<Table, ReferenceError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    plan.validate()?;
    if plan.is_projection() {
        return project(plan, ndjson_lines);
    }
    let mut groups: BTreeMap<Vec<Key>, Vec<Accumulator>> = BTreeMap::new();
    if plan.group_by.is_empty() {
        groups.insert(Vec::new(), plan.aggs.iter().map(Accumulator::new).collect());
    }
    for (index, line) in ndjson_lines.into_iter().enumerate() {
        let document = parse(index, line.as_ref())?;
        if !passes(plan, &document) {
            continue;
        }
        let key = plan.group_by.iter().map(|expr| Key(evaluate(expr, &document))).collect();
        let accumulators =
            groups.entry(key).or_insert_with(|| plan.aggs.iter().map(Accumulator::new).collect());
        for accumulator in accumulators.iter_mut() {
            accumulator.add(&document);
        }
    }
    let groups = groups
        .into_iter()
        .map(|(keys, accumulators)| Group {
            keys: keys.into_iter().map(|key| key.0).collect(),
            aggs: accumulators.into_iter().map(Accumulator::finish).collect(),
        })
        .collect::<Vec<Group>>();
    Ok(finish(plan, candidates(plan, &groups)))
}

/// A projection: the output of every document that passes the filter, in
/// document order, then ordered and limited.
fn project<I, S>(plan: &Plan, ndjson_lines: I) -> Result<Table, ReferenceError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut rows = Vec::new();
    for (index, line) in ndjson_lines.into_iter().enumerate() {
        let document = parse(index, line.as_ref())?;
        if passes(plan, &document) {
            rows.push(plan.output.iter().map(|(_, out)| output(out, &document)).collect());
        }
    }
    Ok(finish_rows(plan, rows))
}

fn output(out: &Out, document: &Value) -> Scalar {
    match out {
        Out::Expr(expr) => evaluate(expr, document),
        Out::Document(path) => {
            let value = path.iter().try_fold(document, |value, key| value.get(key));
            value.map_or(Scalar::Null, |value| document::build(document::leaves(value)))
        }
        Out::Sub(a, b) => sub(&output(a, document), &output(b, document)),
        Out::DivInt(a, divisor) => div_int(&output(a, document), *divisor),
        Out::Group(_) | Out::Agg(_) => unreachable!("validated projections have no groups"),
    }
}

fn parse(index: usize, line: &str) -> Result<Value, ReferenceError> {
    serde_json::from_str(line).map_err(|source| ReferenceError::Parse { line: index + 1, source })
}

fn passes(plan: &Plan, document: &Value) -> bool {
    plan.filter.as_ref().is_none_or(|filter| evaluate(filter, document) == Scalar::Bool(true))
}

/// A scalar ordered by `Scalar::total_cmp`, for group keys and distinct sets.
struct Key(Scalar);

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Key {}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// An aggregate's running state, holding the expression it reads.
enum Accumulator<'a> {
    Count(i64),
    Distinct(&'a Expr, BTreeSet<Key>),
    Min(&'a Expr, Option<i64>),
    Max(&'a Expr, Option<i64>),
}

impl<'a> Accumulator<'a> {
    fn new(agg: &'a Agg) -> Self {
        match agg {
            Agg::CountStar => Self::Count(0),
            Agg::CountDistinct(expr) => Self::Distinct(expr, BTreeSet::new()),
            Agg::Min(expr) => Self::Min(expr, None),
            Agg::Max(expr) => Self::Max(expr, None),
        }
    }

    fn add(&mut self, document: &Value) {
        match self {
            Self::Count(count) => *count += 1,
            Self::Distinct(expr, set) => match evaluate(expr, document) {
                Scalar::Null => {}
                value => {
                    set.insert(Key(value));
                }
            },
            Self::Min(expr, least) => {
                if let Scalar::Int(value) = evaluate(expr, document) {
                    *least = Some(least.map_or(value, |least| least.min(value)));
                }
            }
            Self::Max(expr, greatest) => {
                if let Scalar::Int(value) = evaluate(expr, document) {
                    *greatest = Some(greatest.map_or(value, |greatest| greatest.max(value)));
                }
            }
        }
    }

    fn finish(self) -> Scalar {
        match self {
            Self::Count(count) => Scalar::Int(count),
            Self::Distinct(_, set) => Scalar::Int(i64::try_from(set.len()).unwrap_or(i64::MAX)),
            Self::Min(_, value) | Self::Max(_, value) => value.map_or(Scalar::Null, Scalar::Int),
        }
    }
}

fn evaluate(expr: &Expr, document: &Value) -> Scalar {
    match expr {
        Expr::Path(path) => lookup(document, path),
        Expr::Lit(value) => value.clone(),
        Expr::Eq(a, b) => equal(&evaluate(a, document), &evaluate(b, document)),
        Expr::And(terms) => and(terms.iter().map(|term| evaluate(term, document))),
        Expr::In(value, items) => {
            let value = evaluate(value, document);
            or(items.iter().map(|item| equal(&value, item)))
        }
        Expr::CastInt(value) => cast_int(&evaluate(value, document)),
        Expr::HourOfMicros(value) => hour_of_micros(&evaluate(value, document)),
    }
}

fn lookup(document: &Value, path: &[String]) -> Scalar {
    let mut value = document;
    for key in path {
        match value.get(key) {
            Some(child) => value = child,
            None => return Scalar::Null,
        }
    }
    match value {
        Value::Bool(value) => Scalar::Bool(*value),
        Value::Number(number) => match number.as_i64() {
            Some(value) => Scalar::Int(value),
            None => number.as_f64().map_or(Scalar::Null, Scalar::Float),
        },
        Value::String(value) => Scalar::Str(value.clone()),
        Value::Null | Value::Array(_) | Value::Object(_) => Scalar::Null,
    }
}
