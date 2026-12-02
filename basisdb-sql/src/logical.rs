//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The logical IR: relational operators over typed scalar expressions.
//!
//! The binder builds it from SQL with Postgres semantics and types. It knows
//! nothing about the physical plan, and `lower` decides which shapes it can run.

use std::fmt;

/// A relational operator. Each yields a list of columns.
#[derive(Debug, Clone, PartialEq)]
pub enum Logical {
    /// The table's columns, in catalog order.
    Scan {
        table: String,
    },
    Filter {
        input: Box<Logical>,
        pred: LExpr,
    },
    /// The group keys, then the aggregates.
    Aggregate {
        input: Box<Logical>,
        group: Vec<LExpr>,
        aggs: Vec<LAgg>,
    },
    /// Named output columns.
    Project {
        input: Box<Logical>,
        exprs: Vec<(String, LExpr)>,
    },
    Sort {
        input: Box<Logical>,
        keys: Vec<SortKey>,
    },
    Limit {
        input: Box<Logical>,
        n: u64,
    },
}

impl Logical {
    /// The table the operator reads.
    pub fn table(&self) -> &str {
        match self {
            Self::Scan { table } => table,
            Self::Filter { input, .. }
            | Self::Aggregate { input, .. }
            | Self::Project { input, .. }
            | Self::Sort { input, .. }
            | Self::Limit { input, .. } => input.table(),
        }
    }
}

/// One `ORDER BY` key: an input column index and its direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortKey {
    pub column: usize,
    pub desc: bool,
}

/// A Postgres type of a scalar expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LType {
    Json,
    Text,
    Int,
    Numeric,
    Bool,
    Timestamptz,
    Interval,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Text(String),
    Int(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateField {
    Hour,
    Epoch,
}

/// A typed scalar expression over the columns of the operator's input.
#[derive(Debug, Clone, PartialEq)]
pub enum LExpr {
    Column {
        index: usize,
        ty: LType,
    },
    /// `base -> key` yields json; `base ->> key` (`text`) yields text.
    Get {
        base: Box<LExpr>,
        key: String,
        text: bool,
    },
    Lit(Literal),
    /// `TIMESTAMP WITH TIME ZONE 'epoch'`.
    Epoch,
    /// `INTERVAL 'n microseconds'`.
    IntervalMicros(i64),
    /// `expr::BIGINT`.
    CastInt(Box<LExpr>),
    Arith {
        op: ArithOp,
        left: Box<LExpr>,
        right: Box<LExpr>,
        ty: LType,
    },
    Eq(Box<LExpr>, Box<LExpr>),
    And(Vec<LExpr>),
    In(Box<LExpr>, Vec<Literal>),
    /// `TO_TIMESTAMP(seconds)`.
    ToTimestamp(Box<LExpr>),
    Extract {
        field: DateField,
        expr: Box<LExpr>,
    },
}

/// An aggregate over the rows of one group.
#[derive(Debug, Clone, PartialEq)]
pub enum LAgg {
    CountStar,
    CountDistinct(LExpr),
    Min(LExpr),
    Max(LExpr),
}

impl LExpr {
    pub fn ty(&self) -> LType {
        match self {
            Self::Column { ty, .. } | Self::Arith { ty, .. } => *ty,
            Self::Get { text: false, .. } => LType::Json,
            Self::Get { text: true, .. } | Self::Lit(Literal::Text(_)) => LType::Text,
            Self::Lit(Literal::Int(_)) | Self::CastInt(_) => LType::Int,
            Self::Epoch | Self::ToTimestamp(_) => LType::Timestamptz,
            Self::IntervalMicros(_) => LType::Interval,
            Self::Eq(..) | Self::And(_) | Self::In(..) => LType::Bool,
            Self::Extract { .. } => LType::Numeric,
        }
    }

    /// Rebuilds this node with `f` applied to each direct child expression.
    pub fn try_map_children<E>(
        self,
        mut f: impl FnMut(Self) -> Result<Self, E>,
    ) -> Result<Self, E> {
        let mut child = |e: Box<Self>| f(*e).map(Box::new);
        Ok(match self {
            leaf @ (Self::Column { .. } | Self::Lit(_) | Self::Epoch | Self::IntervalMicros(_)) => {
                leaf
            }
            Self::Get { base, key, text } => Self::Get { base: child(base)?, key, text },
            Self::CastInt(e) => Self::CastInt(child(e)?),
            Self::Arith { op, left, right, ty } => {
                Self::Arith { op, left: child(left)?, right: child(right)?, ty }
            }
            Self::Eq(a, b) => Self::Eq(child(a)?, child(b)?),
            Self::In(e, list) => Self::In(child(e)?, list),
            Self::ToTimestamp(e) => Self::ToTimestamp(child(e)?),
            Self::Extract { field, expr } => Self::Extract { field, expr: child(expr)? },
            Self::And(items) => Self::And(items.into_iter().map(f).collect::<Result<_, _>>()?),
        })
    }
}

impl LAgg {
    pub fn ty(&self) -> LType {
        match self {
            Self::CountStar | Self::CountDistinct(_) => LType::Int,
            Self::Min(e) | Self::Max(e) => e.ty(),
        }
    }
}

impl fmt::Display for LType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Json => "json",
            Self::Text => "text",
            Self::Int => "bigint",
            Self::Numeric => "numeric",
            Self::Bool => "boolean",
            Self::Timestamptz => "timestamp with time zone",
            Self::Interval => "interval",
        })
    }
}

impl fmt::Display for Literal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(s) => write!(f, "'{}'", s.replace('\'', "''")),
            Self::Int(n) => write!(f, "{n}"),
        }
    }
}

impl fmt::Display for LExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Column { index, .. } => write!(f, "${index}"),
            Self::Get { base, key, text } => {
                write!(
                    f,
                    "{base} {} {}",
                    if *text { "->>" } else { "->" },
                    Literal::Text(key.clone())
                )
            }
            Self::Lit(lit) => write!(f, "{lit}"),
            Self::Epoch => f.write_str("TIMESTAMP WITH TIME ZONE 'epoch'"),
            Self::IntervalMicros(n) => write!(f, "INTERVAL '{n} microseconds'"),
            Self::CastInt(e) => write!(f, "({e})::BIGINT"),
            Self::Arith { op, left, right, .. } => {
                let op = match op {
                    ArithOp::Add => "+",
                    ArithOp::Sub => "-",
                    ArithOp::Mul => "*",
                    ArithOp::Div => "/",
                };
                write!(f, "({left} {op} {right})")
            }
            Self::Eq(a, b) => write!(f, "{a} = {b}"),
            Self::And(items) => {
                let items: Vec<String> = items.iter().map(ToString::to_string).collect();
                f.write_str(&items.join(" AND "))
            }
            Self::In(e, list) => {
                let list: Vec<String> = list.iter().map(ToString::to_string).collect();
                write!(f, "{e} IN ({})", list.join(", "))
            }
            Self::ToTimestamp(e) => write!(f, "TO_TIMESTAMP({e})"),
            Self::Extract { field, expr } => {
                let field = match field {
                    DateField::Hour => "HOUR",
                    DateField::Epoch => "EPOCH",
                };
                write!(f, "EXTRACT({field} FROM {expr})")
            }
        }
    }
}

impl fmt::Display for LAgg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CountStar => f.write_str("COUNT(*)"),
            Self::CountDistinct(e) => write!(f, "COUNT(DISTINCT {e})"),
            Self::Min(e) => write!(f, "MIN({e})"),
            Self::Max(e) => write!(f, "MAX({e})"),
        }
    }
}
