//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Projections: plans that return each selected row instead of aggregating.
//!
//! Without `order_by`, morsels run one after another in document order,
//! segment then row, and the scan stops once the limit is met. With it, every
//! morsel keeps its best rows in a buffer of at most twice the limit, pruned
//! by selection, and the buffers merge in the final sort. A row is built only
//! when its order keys can still place it. A result holds at most `MAX_ROWS`
//! rows: a larger one is refused after counting the selected rows, before any
//! row is built.

use std::cmp::Ordering;
use std::ops::Range;

use arrow_array::cast::AsArray;
use arrow_array::types::{Float64Type, Int32Type, Int64Type};
use arrow_array::{Array, ArrayRef};
use arrow_schema::DataType;
use rayon::prelude::*;

use crate::document::{self, Leaf};
use crate::exec::bind::{Bound, Want, bind};
use crate::exec::group::{KeyPart, Reader, resolve};
use crate::exec::{ExecError, morsels, selected};
use crate::output::{compare_rows, finish_rows};
use crate::plan::{Out, Plan, Scalar, Table};
use crate::scalar::{div_int, sub};
use crate::segment::{Column, ScalarType, Segment};

/// The most rows a projection returns. Past it the query is refused, so a
/// `SELECT` without `LIMIT` cannot exhaust a node's memory.
pub const MAX_ROWS: usize = 100_000;

type Row = Vec<Scalar>;

pub(crate) fn execute(plan: &Plan, segments: &[Segment]) -> Result<Table, ExecError> {
    let bound: Vec<Projection<'_>> =
        segments.iter().map(|segment| Projection::bind(plan, segment)).collect();
    let morsels = morsels(&bound, |projection| projection.rows);
    let limit = plan.limit.unwrap_or(usize::MAX);
    if limit > MAX_ROWS {
        let counts: Vec<usize> = morsels
            .par_iter()
            .map(|(projection, rows)| projection.selected(rows).map(|selected| selected.len()))
            .collect::<Result<_, _>>()?;
        let rows = counts.into_iter().sum::<usize>().min(limit);
        if rows > MAX_ROWS {
            return Err(ExecError::TooManyRows { rows });
        }
    }
    let rows = if plan.order_by.is_empty() {
        first(&morsels, limit)?
    } else {
        let keep = limit.min(MAX_ROWS);
        let best: Vec<Vec<Row>> = morsels
            .par_iter()
            .map(|(projection, rows)| projection.best(plan, rows, keep))
            .collect::<Result<_, _>>()?;
        best.into_iter().flatten().collect()
    };
    Ok(finish_rows(plan, rows))
}

/// The first `limit` selected rows in document order.
fn first(morsels: &[(&Projection<'_>, Range<usize>)], limit: usize) -> Result<Vec<Row>, ExecError> {
    let mut found = Vec::new();
    for (projection, rows) in morsels {
        if found.len() == limit {
            break;
        }
        let selected = projection.selected(rows)?;
        let readers = projection.readers(rows)?;
        for row in selected.into_iter().take(limit - found.len()) {
            found.push(build(&readers, row)?);
        }
    }
    Ok(found)
}

/// The plan bound to one segment.
struct Projection<'a> {
    rows: usize,
    filter: Option<Bound<'a>>,
    outputs: Vec<BoundOut<'a>>,
}

enum BoundOut<'a> {
    Expr(Bound<'a>),
    /// The columns under the document's path, each with its path below it.
    Document(Vec<(&'a [String], &'a Column)>),
    Sub(Box<Self>, Box<Self>),
    DivInt(Box<Self>, i64),
}

/// One output column over a morsel.
enum OutReader<'a> {
    Expr(Reader<'a>),
    /// A document's columns and the morsel's first row in the segment.
    Document(&'a [(&'a [String], &'a Column)], usize),
    Sub(Box<Self>, Box<Self>),
    DivInt(Box<Self>, i64),
}

impl<'a> Projection<'a> {
    fn bind(plan: &'a Plan, segment: &'a Segment) -> Self {
        Self {
            rows: segment.rows(),
            filter: plan
                .filter
                .as_ref()
                .map(|filter| bind(filter, segment, Want::Type(ScalarType::Bool))),
            outputs: plan.output.iter().map(|(_, out)| bind_out(out, segment)).collect(),
        }
    }

    fn selected(&self, rows: &Range<usize>) -> Result<Vec<usize>, ExecError> {
        Ok(selected(self.filter.as_ref(), rows)?)
    }

    fn readers(&self, rows: &Range<usize>) -> Result<Vec<OutReader<'_>>, ExecError> {
        self.outputs.iter().map(|out| OutReader::new(out, rows)).collect()
    }

    /// The morsel's selected rows that can still be among the plan's first
    /// `keep`: at most `2 * keep`, and every row the final sort could place
    /// within `keep`.
    fn best(&self, plan: &Plan, rows: &Range<usize>, keep: usize) -> Result<Vec<Row>, ExecError> {
        let selected = self.selected(rows)?;
        if keep == 0 || selected.is_empty() {
            return Ok(Vec::new());
        }
        let readers = self.readers(rows)?;
        let compare = |a: &Row, b: &Row| compare_rows(plan, a, b);
        let mut kept: Vec<Row> = Vec::new();
        let mut worst: Option<Row> = None;
        for row in selected {
            if let Some(worst) = &worst
                && order_keys(plan, &readers, row, worst)? == Ordering::Greater
            {
                continue;
            }
            kept.push(build(&readers, row)?);
            if kept.len() == 2 * keep {
                kept.select_nth_unstable_by(keep - 1, compare);
                kept.truncate(keep);
                worst = kept.last().cloned();
            }
        }
        Ok(kept)
    }
}

/// How the row's order keys compare with a built row's, so a row strictly
/// after the worst kept one is skipped before it is built.
fn order_keys(
    plan: &Plan,
    readers: &[OutReader<'_>],
    row: usize,
    worst: &[Scalar],
) -> Result<Ordering, ExecError> {
    for &(column, descending) in &plan.order_by {
        let ordering = readers[column].value(row)?.total_cmp(&worst[column]);
        let ordering = if descending { ordering.reverse() } else { ordering };
        if ordering.is_ne() {
            return Ok(ordering);
        }
    }
    Ok(Ordering::Equal)
}

fn build(readers: &[OutReader<'_>], row: usize) -> Result<Row, ExecError> {
    readers.iter().map(|reader| reader.value(row)).collect()
}

fn bind_out<'a>(out: &'a Out, segment: &'a Segment) -> BoundOut<'a> {
    match out {
        Out::Expr(expr) => BoundOut::Expr(bind(expr, segment, Want::Any)),
        Out::Document(path) => BoundOut::Document(
            segment
                .columns()
                .iter()
                .filter_map(|column| Some((column.path.strip_prefix(path.as_slice())?, column)))
                .collect(),
        ),
        Out::Sub(a, b) => {
            BoundOut::Sub(Box::new(bind_out(a, segment)), Box::new(bind_out(b, segment)))
        }
        Out::DivInt(a, divisor) => BoundOut::DivInt(Box::new(bind_out(a, segment)), *divisor),
        Out::Group(_) | Out::Agg(_) => unreachable!("validated projections have no groups"),
    }
}

impl<'a> OutReader<'a> {
    fn new(out: &'a BoundOut<'a>, rows: &Range<usize>) -> Result<Self, ExecError> {
        Ok(match out {
            BoundOut::Expr(bound) => Self::Expr(Reader::new(bound, rows)?),
            BoundOut::Document(columns) => Self::Document(columns, rows.start),
            BoundOut::Sub(a, b) => {
                Self::Sub(Box::new(Self::new(a, rows)?), Box::new(Self::new(b, rows)?))
            }
            BoundOut::DivInt(a, divisor) => Self::DivInt(Box::new(Self::new(a, rows)?), *divisor),
        })
    }

    fn value(&self, row: usize) -> Result<Scalar, ExecError> {
        Ok(match self {
            Self::Expr(reader) => scalar(reader, row),
            Self::Document(columns, start) => {
                let mut leaves = Vec::with_capacity(columns.len());
                for (path, column) in *columns {
                    if let Some(leaf) = leaf(column, start + row)? {
                        leaves.push((*path, leaf));
                    }
                }
                document::build(leaves)
            }
            Self::Sub(a, b) => sub(&a.value(row)?, &b.value(row)?),
            Self::DivInt(a, divisor) => div_int(&a.value(row)?, *divisor),
        })
    }
}

fn scalar(reader: &Reader<'_>, row: usize) -> Scalar {
    match reader.part(row) {
        KeyPart::Null => Scalar::Null,
        KeyPart::Bool(value) => Scalar::Bool(value),
        KeyPart::Int(value) => Scalar::Int(value),
        KeyPart::Float(bits) => Scalar::Float(f64::from_bits(bits)),
        KeyPart::Str(value) => Scalar::Str(value.to_owned()),
        KeyPart::Dict(key) => reader
            .dictionary()
            .map_or(Scalar::Null, |dictionary| Scalar::Str(resolve(dictionary, key).to_owned())),
    }
}

/// The column's leaf at `row` of its segment, if the row has one.
fn leaf(column: &Column, row: usize) -> Result<Option<Leaf<'_>>, serde_json::Error> {
    let array = &column.array;
    if array.is_null(row) {
        return Ok(None);
    }
    Ok(Some(match column.ty {
        ScalarType::Bool => Leaf::Bool(array.as_boolean().value(row)),
        ScalarType::Int => Leaf::Int(array.as_primitive::<Int64Type>().value(row)),
        ScalarType::Float => Leaf::Float(array.as_primitive::<Float64Type>().value(row)),
        ScalarType::Str => Leaf::Str(text(array, row)),
        ScalarType::Json => Leaf::Array(serde_json::from_str(text(array, row))?),
    }))
}

fn text(array: &ArrayRef, row: usize) -> &str {
    match array.data_type() {
        DataType::Dictionary(_, _) => {
            let dictionary = array.as_dictionary::<Int32Type>();
            resolve(dictionary.values().as_string::<i32>(), dictionary.keys().value(row))
        }
        _ => array.as_string::<i32>().value(row),
    }
}
