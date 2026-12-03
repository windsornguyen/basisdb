//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The row engine: runs a logical query over the rows of one table, read at
//! one snapshot, with Postgres semantics.

mod aggregate;
mod eval;
mod order;

use basisdb_mvcc::Value;

pub(crate) use eval::{eval, to_value};

/// Whether a WHERE or HAVING predicate keeps `row`. Only TRUE keeps it, so
/// NULL drops it like FALSE.
pub(crate) fn keeps(pred: &crate::logical::LExpr, row: &[Value]) -> Result<bool, RowError> {
    Ok(eval(pred, row)? == Value::Bool(true))
}

use crate::logical::Logical;

/// A statement that fails while it reads or computes rows.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RowError {
    #[error(transparent)]
    Storage(#[from] crate::kv::KvError),
    #[error("The value of {0} is out of range for type bigint.")]
    Overflow(String),
    #[error("Division by zero.")]
    DivisionByZero,
    #[error("The text {0} is not a valid bigint.")]
    InvalidInteger(String),
    #[error("Column {column} of table {table} cannot hold NULL.")]
    NotNull { table: String, column: String },
    #[error("Table {table} already has a row with primary key {key}.")]
    Unique { table: String, key: String },
    #[error("Table {0} already exists.")]
    DuplicateTable(String),
    #[error("Table {0} does not exist.")]
    UndefinedTable(String),
    #[error("The statement changes {rows} rows. The limit is {limit}.")]
    TooManyRows { rows: usize, limit: usize },
    #[error("Another statement changed what this one read. Retry it.")]
    Conflict,
    #[error("The row engine cannot compute {0}.")]
    Unsupported(String),
    #[error("A stored row or table description does not decode: {0}")]
    Corrupt(String),
}

impl RowError {
    /// The Postgres error code a client sees.
    pub fn sqlstate(&self) -> &'static str {
        match self {
            Self::Storage(error) => error.sqlstate(),
            Self::Overflow(_) => "22003",
            Self::DivisionByZero => "22012",
            Self::InvalidInteger(_) => "22P02",
            Self::NotNull { .. } => "23502",
            Self::Unique { .. } => "23505",
            Self::DuplicateTable(_) => "42P07",
            Self::UndefinedTable(_) => "42P01",
            Self::TooManyRows { .. } => "54000",
            Self::Conflict => "40001",
            Self::Unsupported(_) => "0A000",
            Self::Corrupt(_) => "XX000",
        }
    }
}

/// Runs `plan` over `rows`, the scanned table's rows in key order.
pub fn run(plan: &Logical, rows: Vec<Vec<Value>>) -> Result<Vec<Vec<Value>>, RowError> {
    match plan {
        Logical::Scan { .. } => Ok(rows),
        Logical::Filter { input, pred } => {
            let mut kept = Vec::new();
            for row in run(input, rows)? {
                if keeps(pred, &row)? {
                    kept.push(row);
                }
            }
            Ok(kept)
        }
        Logical::Aggregate { input, group, aggs } => aggregate::run(group, aggs, run(input, rows)?),
        Logical::Project { input, exprs } => run(input, rows)?
            .iter()
            .map(|row| exprs.iter().map(|(_, e)| eval(e, row)).collect())
            .collect(),
        Logical::Sort { input, keys } => {
            let mut rows = run(input, rows)?;
            order::sort(&mut rows, keys);
            Ok(rows)
        }
        Logical::Limit { input, limit, offset } => {
            let rows =
                run(input, rows)?.into_iter().skip(usize::try_from(*offset).unwrap_or(usize::MAX));
            Ok(match limit {
                Some(n) => rows.take(usize::try_from(*n).unwrap_or(usize::MAX)).collect(),
                None => rows.collect(),
            })
        }
    }
}
