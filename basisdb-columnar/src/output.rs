//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The last step every executor shares: output columns, order and limit.

use std::cmp::Ordering;
use std::io::{self, Write};

use rayon::prelude::*;

use crate::plan::{Out, Plan, Scalar, Table};
use crate::scalar::{div_int, sub};

/// One finished group: its key values and its aggregate values, in plan order.
pub(crate) struct Group {
    pub(crate) keys: Vec<Scalar>,
    pub(crate) aggs: Vec<Scalar>,
}

/// Evaluates `plan.output` for each group and keeps the rows that can reach
/// the result: with a limit, only the first `plan.limit` in plan order, so a
/// caller holding part of the groups returns no more rows than the result has.
/// The plan must have passed `Plan::validate`.
pub(crate) fn candidates(plan: &Plan, groups: &[Group]) -> Vec<Vec<Scalar>> {
    let mut rows: Vec<Vec<Scalar>> = groups
        .iter()
        .map(|group| plan.output.iter().map(|(_, out)| evaluate(out, group)).collect())
        .collect();
    if let Some(limit) = plan.limit
        && limit < rows.len()
    {
        rows.select_nth_unstable_by(limit, |a, b| compare_rows(plan, a, b));
        rows.truncate(limit);
    }
    rows
}

/// Sorts and limits candidate rows into the result.
pub(crate) fn finish(plan: &Plan, rows: Vec<Vec<Scalar>>) -> Table {
    sort(plan, rows)
}

/// Orders and limits a projection's rows, which arrive in document order.
pub(crate) fn finish_rows(plan: &Plan, mut rows: Vec<Vec<Scalar>>) -> Table {
    if !plan.order_by.is_empty() {
        return sort(plan, rows);
    }
    if let Some(limit) = plan.limit {
        rows.truncate(limit);
    }
    table(plan, rows)
}

/// Sorts the rows and keeps the first `plan.limit`. With a limit below the
/// row count, only the first rows are sorted: a selection puts them in front
/// first.
fn sort(plan: &Plan, mut rows: Vec<Vec<Scalar>>) -> Table {
    let compare = |a: &Vec<Scalar>, b: &Vec<Scalar>| compare_rows(plan, a, b);
    match plan.limit {
        Some(limit) if limit < rows.len() => {
            rows.select_nth_unstable_by(limit, compare);
            rows.split_off(limit).into_par_iter().for_each(drop);
            rows.sort_unstable_by(compare);
        }
        _ => rows.par_sort_unstable_by(compare),
    }
    table(plan, rows)
}

fn table(plan: &Plan, rows: Vec<Vec<Scalar>>) -> Table {
    Table { columns: plan.output.iter().map(|(name, _)| name.clone()).collect(), rows }
}

fn evaluate(out: &Out, group: &Group) -> Scalar {
    match out {
        Out::Group(index) => group.keys[*index].clone(),
        Out::Agg(index) => group.aggs[*index].clone(),
        Out::Sub(a, b) => sub(&evaluate(a, group), &evaluate(b, group)),
        Out::DivInt(a, divisor) => div_int(&evaluate(a, group), *divisor),
        Out::Expr(_) | Out::Document(_) => unreachable!("validated plans aggregate no rows"),
    }
}

/// Plan order: the `order_by` keys, then every output column ascending.
pub(crate) fn compare_rows(plan: &Plan, a: &[Scalar], b: &[Scalar]) -> Ordering {
    let keyed = plan.order_by.iter().map(|&(index, descending)| {
        let ordering = a[index].total_cmp(&b[index]);
        if descending { ordering.reverse() } else { ordering }
    });
    let ties = a.iter().zip(b).map(|(a, b)| a.total_cmp(b));
    keyed.chain(ties).find(|ordering| ordering.is_ne()).unwrap_or(Ordering::Equal)
}

impl Table {
    /// Writes the table as tab-separated values with a header line, in
    /// `ClickHouse`'s `TabSeparatedWithNames` escaping, with `\N` for `Null`.
    pub fn write_tsv(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(out, "{}", self.columns.join("\t"))?;
        for row in &self.rows {
            for (index, value) in row.iter().enumerate() {
                if index > 0 {
                    out.write_all(b"\t")?;
                }
                match value {
                    Scalar::Null => out.write_all(b"\\N")?,
                    Scalar::Bool(value) => write!(out, "{value}")?,
                    Scalar::Int(value) => write!(out, "{value}")?,
                    Scalar::Float(value) => write!(out, "{value}")?,
                    Scalar::Str(value) => write_escaped(out, value)?,
                }
            }
            out.write_all(b"\n")?;
        }
        Ok(())
    }
}

fn write_escaped(out: &mut impl Write, value: &str) -> io::Result<()> {
    for byte in value.bytes() {
        match byte {
            b'\t' => out.write_all(b"\\t")?,
            b'\n' => out.write_all(b"\\n")?,
            b'\\' => out.write_all(b"\\\\")?,
            byte => out.write_all(&[byte])?,
        }
    }
    Ok(())
}
