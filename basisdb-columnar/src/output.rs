//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The last step every executor shares: output columns, order and limit.

use std::cmp::Ordering;
use std::io::{self, Write};

use rayon::prelude::*;

use crate::plan::{Out, Plan, Scalar, Table};

/// One finished group: its key values and its aggregate values, in plan order.
pub(crate) struct Group {
    pub(crate) keys: Vec<Scalar>,
    pub(crate) aggs: Vec<Scalar>,
}

/// Evaluates `plan.output` for each group, then sorts and limits the rows.
/// With a limit below the row count, only the first rows are sorted: a
/// selection puts them in front first. The plan must have passed
/// `Plan::validate`.
pub(crate) fn finish(plan: &Plan, groups: Vec<Group>) -> Table {
    let mut rows: Vec<Vec<Scalar>> = groups
        .into_par_iter()
        .map(|group| plan.output.iter().map(|(_, out)| evaluate(out, &group)).collect())
        .collect();
    let compare = |a: &Vec<Scalar>, b: &Vec<Scalar>| compare_rows(plan, a, b);
    match plan.limit {
        Some(limit) if limit < rows.len() => {
            rows.select_nth_unstable_by(limit, compare);
            rows.split_off(limit).into_par_iter().for_each(drop);
            rows.sort_unstable_by(compare);
        }
        _ => rows.par_sort_unstable_by(compare),
    }
    Table { columns: plan.output.iter().map(|(name, _)| name.clone()).collect(), rows }
}

fn evaluate(out: &Out, group: &Group) -> Scalar {
    match out {
        Out::Group(index) => group.keys[*index].clone(),
        Out::Agg(index) => group.aggs[*index].clone(),
        Out::Sub(a, b) => match (evaluate(a, group), evaluate(b, group)) {
            (Scalar::Int(a), Scalar::Int(b)) => a.checked_sub(b).map_or(Scalar::Null, Scalar::Int),
            _ => Scalar::Null,
        },
        Out::DivInt(a, divisor) => match evaluate(a, group) {
            Scalar::Int(a) => a.checked_div(*divisor).map_or(Scalar::Null, Scalar::Int),
            _ => Scalar::Null,
        },
    }
}

fn compare_rows(plan: &Plan, a: &[Scalar], b: &[Scalar]) -> Ordering {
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
