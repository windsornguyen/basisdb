//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The columnar plan: a filter, then either a grouped aggregation or a
//! projection of each row, and an ordered output, over schemaless JSON
//! documents.
//!
//! A path reads the scalar at that position in each document. Objects and
//! arrays are not scalars, so a path that ends at one reads `Scalar::Null`.
//! Comparisons follow SQL: a `Null` operand makes the result `Null`, values of
//! different types compare as `Null`, floats compare by `f64::total_cmp`, and
//! a filter keeps only rows where it is `Bool(true)`.

use std::cmp::Ordering;

/// The object keys from the document root to a leaf, such as
/// `["commit", "collection"]`.
pub type Path = Vec<String>;

/// One value of a document leaf or of an expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Scalar {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

/// A scalar expression over one document.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A missing path or a JSON null reads `Scalar::Null`.
    Path(Path),
    Lit(Scalar),
    /// `Null` when either side is `Null` or the two types differ.
    Eq(Box<Expr>, Box<Expr>),
    /// Three-valued AND: `false` wins over `Null`, which wins over `true`.
    And(Vec<Expr>),
    /// `true` when the value equals one item; otherwise SQL's OR of `Eq`.
    In(Box<Expr>, Vec<Scalar>),
    /// A string or number path to `i64`. A float converts only when it is
    /// integral and in range; anything else is `Null`.
    CastInt(Box<Expr>),
    /// The UTC hour 0..23 of a unix-microsecond `i64`.
    HourOfMicros(Box<Expr>),
}

/// An aggregate over the rows of one group. Aggregates skip `Null` inputs.
#[derive(Debug, Clone, PartialEq)]
pub enum Agg {
    CountStar,
    CountDistinct(Expr),
    /// The least `Int` input, or `Null` when there is none.
    Min(Expr),
    /// The greatest `Int` input, or `Null` when there is none.
    Max(Expr),
}

/// One result column, computed from a group's keys and aggregates, or in a
/// projection from one row.
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// The group key at this index of `Plan::group_by`.
    Group(usize),
    /// The aggregate at this index of `Plan::aggs`.
    Agg(usize),
    /// A projection's row expression.
    Expr(Expr),
    /// A projection's JSON text of the value at this path, rebuilt from the
    /// row's leaves; the empty path is the whole document. JSON nulls and
    /// empty objects have no leaves, so they are left out, and object keys
    /// come out sorted, since segments do not record their order. `Null`
    /// when the path holds no leaf.
    Document(Path),
    /// `Int` minus `Int`; `Null` on any other input or on overflow.
    Sub(Box<Out>, Box<Out>),
    /// `Int` divided by a nonzero constant, truncating, for unit conversion.
    DivInt(Box<Out>, i64),
}

/// A query over one table of JSON documents.
///
/// A plan with neither `group_by` nor `aggs` is a projection: it yields one
/// row per document that passes the filter, in document order unless
/// `order_by` says otherwise. Any other plan aggregates, and without
/// `group_by` it yields one row, even over no documents.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub aggs: Vec<Agg>,
    /// The result columns, in order.
    pub output: Vec<(String, Out)>,
    /// Output column indexes, each with `true` for descending. Ties break by
    /// every output column ascending, so results are deterministic.
    pub order_by: Vec<(usize, bool)>,
    pub limit: Option<usize>,
}

/// A query result.
#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Scalar>>,
}

/// A plan that refers past its own lists.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PlanError {
    #[error("Output column {column} reads group key {index}, but the plan groups by {len} keys.")]
    GroupOutOfRange { column: usize, index: usize, len: usize },
    #[error("Output column {column} reads aggregate {index}, but the plan has {len} aggregates.")]
    AggOutOfRange { column: usize, index: usize, len: usize },
    #[error("Output column {column} divides by zero.")]
    DivideByZero { column: usize },
    #[error("The plan orders by output column {index}, but it has {len} output columns.")]
    OrderOutOfRange { index: usize, len: usize },
    #[error("Output column {column} reads a row, but the plan aggregates.")]
    RowInAggregate { column: usize },
}

impl Plan {
    /// Checks every index in `output` and `order_by`, so executors can index
    /// keys, aggregates and rows directly.
    pub fn validate(&self) -> Result<(), PlanError> {
        for (column, (_, out)) in self.output.iter().enumerate() {
            self.validate_out(column, out)?;
        }
        let len = self.output.len();
        match self.order_by.iter().find(|(index, _)| *index >= len) {
            Some(&(index, _)) => Err(PlanError::OrderOutOfRange { index, len }),
            None => Ok(()),
        }
    }

    /// Whether the plan projects rows rather than aggregating them.
    pub fn is_projection(&self) -> bool {
        self.group_by.is_empty() && self.aggs.is_empty()
    }

    /// Every path the plan reads, once each, in first-use order, or `None`
    /// when it reads a document, which spans every path under it.
    pub fn paths(&self) -> Option<Vec<Path>> {
        let mut paths = Vec::new();
        let aggs = self.aggs.iter().filter_map(|agg| match agg {
            Agg::CountStar => None,
            Agg::CountDistinct(expr) | Agg::Min(expr) | Agg::Max(expr) => Some(expr),
        });
        for expr in self.filter.iter().chain(&self.group_by).chain(aggs) {
            expr.collect_paths(&mut paths);
        }
        for (_, out) in &self.output {
            out.collect_paths(&mut paths)?;
        }
        Some(paths)
    }

    fn validate_out(&self, column: usize, out: &Out) -> Result<(), PlanError> {
        match out {
            Out::Group(index) if *index >= self.group_by.len() => {
                Err(PlanError::GroupOutOfRange { column, index: *index, len: self.group_by.len() })
            }
            Out::Agg(index) if *index >= self.aggs.len() => {
                Err(PlanError::AggOutOfRange { column, index: *index, len: self.aggs.len() })
            }
            Out::Expr(_) | Out::Document(_) if !self.is_projection() => {
                Err(PlanError::RowInAggregate { column })
            }
            Out::Group(_) | Out::Agg(_) | Out::Expr(_) | Out::Document(_) => Ok(()),
            Out::Sub(a, b) => {
                self.validate_out(column, a)?;
                self.validate_out(column, b)
            }
            Out::DivInt(_, 0) => Err(PlanError::DivideByZero { column }),
            Out::DivInt(a, _) => self.validate_out(column, a),
        }
    }
}

impl Out {
    fn collect_paths(&self, paths: &mut Vec<Path>) -> Option<()> {
        match self {
            Self::Group(_) | Self::Agg(_) => Some(()),
            Self::Expr(expr) => {
                expr.collect_paths(paths);
                Some(())
            }
            Self::Document(_) => None,
            Self::Sub(a, b) => {
                a.collect_paths(paths)?;
                b.collect_paths(paths)
            }
            Self::DivInt(a, _) => a.collect_paths(paths),
        }
    }
}

impl Expr {
    pub(crate) fn collect_paths(&self, paths: &mut Vec<Path>) {
        match self {
            Self::Path(path) => {
                if !paths.contains(path) {
                    paths.push(path.clone());
                }
            }
            Self::Lit(_) => {}
            Self::Eq(a, b) => {
                a.collect_paths(paths);
                b.collect_paths(paths);
            }
            Self::And(terms) => terms.iter().for_each(|term| term.collect_paths(paths)),
            Self::In(value, _) | Self::CastInt(value) | Self::HourOfMicros(value) => {
                value.collect_paths(paths);
            }
        }
    }
}

impl Scalar {
    /// A total order for sorting and grouping: `Null`, then `Bool`, `Int`,
    /// `Float` and `Str`, each by value. Floats order by `f64::total_cmp`.
    pub fn total_cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => a.cmp(b),
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => a.total_cmp(b),
            (Self::Str(a), Self::Str(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Bool(_) => 1,
            Self::Int(_) => 2,
            Self::Float(_) => 3,
            Self::Str(_) => 4,
        }
    }
}
