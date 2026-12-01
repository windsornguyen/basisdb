//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The logical IR: statements, relational operators and typed scalar
//! expressions.
//!
//! The binder builds it from SQL with Postgres semantics and types. It knows
//! nothing about where the rows live: the row engine runs it over a table in
//! the KV store, and `lower` turns the shapes the columnar plan can run into
//! that plan.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::catalog::TableDesc;

/// One bound statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Query(Logical),
    CreateTable(TableDesc),
    DropTable {
        name: String,
    },
    /// Each row is full width, in the table's column order.
    Insert {
        table: String,
        rows: Vec<Vec<LExpr>>,
    },
    /// Each set names a column by its index in the table.
    Update {
        table: String,
        sets: Vec<(usize, LExpr)>,
        filter: Option<LExpr>,
    },
    Delete {
        table: String,
        filter: Option<LExpr>,
    },
}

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
    /// Each output row is the group keys, then the aggregates.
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
    /// Skips `offset` rows, then keeps at most `limit`.
    Limit {
        input: Box<Logical>,
        limit: Option<u64>,
        offset: u64,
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

    /// The filter applied to the scan itself, before any grouping.
    pub fn scan_filter(&self) -> Option<&LExpr> {
        match self {
            Self::Filter { input, pred } if matches!(**input, Self::Scan { .. }) => Some(pred),
            Self::Scan { .. } => None,
            Self::Filter { input, .. }
            | Self::Aggregate { input, .. }
            | Self::Project { input, .. }
            | Self::Sort { input, .. }
            | Self::Limit { input, .. } => input.scan_filter(),
        }
    }

    /// The named output columns of the select list.
    pub fn columns(&self) -> &[(String, LExpr)] {
        match self {
            Self::Limit { input, .. } | Self::Sort { input, .. } => input.columns(),
            Self::Project { exprs, .. } => exprs,
            Self::Scan { .. } | Self::Filter { .. } | Self::Aggregate { .. } => &[],
        }
    }
}

/// One `ORDER BY` key: an input column index, its direction and where its
/// nulls sort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortKey {
    pub column: usize,
    pub desc: bool,
    pub nulls_first: bool,
}

/// A Postgres type of a scalar expression. `Unknown` is the type of a bare
/// `NULL`, which takes the type of whatever it meets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LType {
    Json,
    Text,
    Int,
    Numeric,
    Bool,
    Timestamptz,
    Interval,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Text(String),
    Int(i64),
    Bool(bool),
    Null,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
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
    /// `base -> key` yields json, and `base ->> key` (`text`) yields text.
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
    Neg(Box<LExpr>),
    Cmp {
        op: CmpOp,
        left: Box<LExpr>,
        right: Box<LExpr>,
    },
    And(Vec<LExpr>),
    Or(Vec<LExpr>),
    Not(Box<LExpr>),
    IsNull {
        expr: Box<LExpr>,
        negated: bool,
    },
    In(Box<LExpr>, Vec<Literal>),
    /// `CASE WHEN c THEN v ... ELSE otherwise END`, of type `ty`.
    Case {
        arms: Vec<(LExpr, LExpr)>,
        otherwise: Option<Box<LExpr>>,
        ty: LType,
    },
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
    Count(LExpr),
    CountDistinct(LExpr),
    Sum(LExpr),
    Min(LExpr),
    Max(LExpr),
}

impl Literal {
    pub fn ty(&self) -> LType {
        match self {
            Self::Text(_) => LType::Text,
            Self::Int(_) => LType::Int,
            Self::Bool(_) => LType::Bool,
            Self::Null => LType::Unknown,
        }
    }
}

impl LExpr {
    pub fn ty(&self) -> LType {
        match self {
            Self::Column { ty, .. } | Self::Arith { ty, .. } | Self::Case { ty, .. } => *ty,
            Self::Get { text: false, .. } => LType::Json,
            Self::Get { text: true, .. } => LType::Text,
            Self::Lit(lit) => lit.ty(),
            Self::CastInt(_) => LType::Int,
            Self::Neg(e) => e.ty(),
            Self::Epoch | Self::ToTimestamp(_) => LType::Timestamptz,
            Self::IntervalMicros(_) => LType::Interval,
            Self::Cmp { .. }
            | Self::And(_)
            | Self::Or(_)
            | Self::Not(_)
            | Self::IsNull { .. }
            | Self::In(..) => LType::Bool,
            Self::Extract { .. } => LType::Numeric,
        }
    }

    /// Rebuilds this node with `f` applied to each direct child expression.
    pub fn try_map_children<E>(
        self,
        mut f: impl FnMut(Self) -> Result<Self, E>,
    ) -> Result<Self, E> {
        let child = |e: Box<Self>, f: &mut dyn FnMut(Self) -> Result<Self, E>| f(*e).map(Box::new);
        Ok(match self {
            leaf @ (Self::Column { .. } | Self::Lit(_) | Self::Epoch | Self::IntervalMicros(_)) => {
                leaf
            }
            Self::Get { base, key, text } => Self::Get { base: child(base, &mut f)?, key, text },
            Self::CastInt(e) => Self::CastInt(child(e, &mut f)?),
            Self::Neg(e) => Self::Neg(child(e, &mut f)?),
            Self::Not(e) => Self::Not(child(e, &mut f)?),
            Self::IsNull { expr, negated } => Self::IsNull { expr: child(expr, &mut f)?, negated },
            Self::Arith { op, left, right, ty } => {
                Self::Arith { op, left: child(left, &mut f)?, right: child(right, &mut f)?, ty }
            }
            Self::Cmp { op, left, right } => {
                Self::Cmp { op, left: child(left, &mut f)?, right: child(right, &mut f)? }
            }
            Self::In(e, list) => Self::In(child(e, &mut f)?, list),
            Self::ToTimestamp(e) => Self::ToTimestamp(child(e, &mut f)?),
            Self::Extract { field, expr } => Self::Extract { field, expr: child(expr, &mut f)? },
            Self::And(items) => Self::And(items.into_iter().map(&mut f).collect::<Result<_, _>>()?),
            Self::Or(items) => Self::Or(items.into_iter().map(&mut f).collect::<Result<_, _>>()?),
            Self::Case { arms, otherwise, ty } => Self::Case {
                arms: arms
                    .into_iter()
                    .map(|(when, then)| Ok((f(when)?, f(then)?)))
                    .collect::<Result<_, E>>()?,
                otherwise: otherwise.map(|e| child(e, &mut f)).transpose()?,
                ty,
            },
        })
    }
}

impl LAgg {
    pub fn ty(&self) -> LType {
        match self {
            Self::CountStar | Self::Count(_) | Self::CountDistinct(_) => LType::Int,
            Self::Sum(_) => LType::Numeric,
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
            Self::Unknown => "unknown",
        })
    }
}

impl fmt::Display for Literal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(s) => write!(f, "'{}'", s.replace('\'', "''")),
            Self::Int(n) => write!(f, "{n}"),
            Self::Bool(b) => f.write_str(if *b { "TRUE" } else { "FALSE" }),
            Self::Null => f.write_str("NULL"),
        }
    }
}

impl fmt::Display for CmpOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        })
    }
}

fn join(f: &mut fmt::Formatter<'_>, items: &[LExpr], separator: &str) -> fmt::Result {
    let items: Vec<String> = items.iter().map(ToString::to_string).collect();
    f.write_str(&items.join(separator))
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
            Self::Neg(e) => write!(f, "(-{e})"),
            Self::Cmp { op, left, right } => write!(f, "{left} {op} {right}"),
            Self::And(items) => join(f, items, " AND "),
            Self::Or(items) => {
                f.write_str("(")?;
                join(f, items, " OR ")?;
                f.write_str(")")
            }
            Self::Not(e) => write!(f, "NOT ({e})"),
            Self::IsNull { expr, negated } => {
                write!(f, "{expr} IS {}NULL", if *negated { "NOT " } else { "" })
            }
            Self::In(e, list) => {
                let list: Vec<String> = list.iter().map(ToString::to_string).collect();
                write!(f, "{e} IN ({})", list.join(", "))
            }
            Self::Case { arms, otherwise, .. } => {
                f.write_str("CASE")?;
                for (when, then) in arms {
                    write!(f, " WHEN {when} THEN {then}")?;
                }
                if let Some(e) = otherwise {
                    write!(f, " ELSE {e}")?;
                }
                f.write_str(" END")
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
            Self::Count(e) => write!(f, "COUNT({e})"),
            Self::CountDistinct(e) => write!(f, "COUNT(DISTINCT {e})"),
            Self::Sum(e) => write!(f, "SUM({e})"),
            Self::Min(e) => write!(f, "MIN({e})"),
            Self::Max(e) => write!(f, "MAX({e})"),
        }
    }
}
