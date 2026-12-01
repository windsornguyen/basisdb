//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Lowers the logical IR to a columnar plan. A shape the plan cannot express
//! is an error, never an approximation.
//!
//! The plan has no time type: every `timestamp with time zone` lowers to unix
//! microseconds, an `i64`.

use basisdb_columnar::plan::{Agg, Expr, Out, Path, Plan, PlanError, Scalar};

use crate::logical::{ArithOp, CmpOp, DateField, LAgg, LExpr, LType, Literal, Logical};

const MICROS_PER_SECOND: i64 = 1_000_000;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum LowerError {
    #[error("The columnar plan cannot run {0}.")]
    Shape(&'static str),
    #[error("The columnar plan cannot compute {0}.")]
    Expr(String),
    #[error("The columnar plan cannot compute the aggregate {0}.")]
    Agg(String),
    #[error("The columnar plan cannot compute the output column {0}.")]
    Output(String),
    #[error(transparent)]
    Plan(#[from] PlanError),
}

/// Lowers `Limit(Sort(Project(Aggregate(Filter(Scan)))))`, where the limit,
/// the sort, the aggregate and the filter are optional. Without the
/// aggregate the plan is a projection of each row.
pub fn lower(logical: &Logical) -> Result<Plan, LowerError> {
    let (limit, logical) = match logical {
        Logical::Limit { input, limit: Some(n), offset: 0 } => {
            (Some(usize::try_from(*n).unwrap_or(usize::MAX)), &**input)
        }
        Logical::Limit { .. } => return Err(LowerError::Shape("OFFSET")),
        other => (None, other),
    };
    let (order_by, logical) = match logical {
        // The plan sorts nulls where Postgres does by default, after values ascending.
        Logical::Sort { keys, .. } if keys.iter().any(|key| key.nulls_first != key.desc) => {
            return Err(LowerError::Shape("NULLS FIRST or NULLS LAST against the default"));
        }
        Logical::Sort { input, keys } => {
            (keys.iter().map(|key| (key.column, key.desc)).collect(), &**input)
        }
        other => (Vec::new(), other),
    };
    let Logical::Project { input, exprs } = logical else {
        return Err(LowerError::Shape("a query that does not end in a select list"));
    };
    let (source, group, aggs, input): (Source, &[LExpr], &[LAgg], &Logical) = match &**input {
        Logical::Aggregate { input, group, aggs } => {
            (Source::Groups(group.len()), group, aggs, input)
        }
        other => (Source::Rows, &[], &[], other),
    };
    let (filter, input) = match input {
        Logical::Filter { input, pred } => (Some(expr(pred)?), &**input),
        other => (None, other),
    };
    let Logical::Scan { .. } = input else {
        return Err(LowerError::Shape("a nested query"));
    };
    let plan = Plan {
        filter,
        group_by: group.iter().map(expr).collect::<Result<_, _>>()?,
        aggs: aggs.iter().map(agg).collect::<Result<_, _>>()?,
        output: exprs
            .iter()
            .map(|(name, e)| Ok((name.clone(), out(e, source)?)))
            .collect::<Result<_, LowerError>>()?,
        order_by,
        limit,
    };
    plan.validate()?;
    Ok(plan)
}

fn expr(e: &LExpr) -> Result<Expr, LowerError> {
    match e {
        LExpr::Get { text: true, .. } => path(e).map(Expr::Path),
        LExpr::Lit(lit) => Ok(Expr::Lit(scalar(lit))),
        LExpr::CastInt(inner) => Ok(Expr::CastInt(Box::new(expr(inner)?))),
        LExpr::Cmp { op: CmpOp::Eq, left, right } => {
            Ok(Expr::Eq(Box::new(expr(left)?), Box::new(expr(right)?)))
        }
        LExpr::And(items) => Ok(Expr::And(items.iter().map(expr).collect::<Result<_, _>>()?)),
        LExpr::In(e, list) => Ok(Expr::In(Box::new(expr(e)?), list.iter().map(scalar).collect())),
        LExpr::Extract { field: DateField::Hour, expr: ts } => hour(ts),
        e if e.ty() == LType::Timestamptz => micros(e),
        other => Err(LowerError::Expr(other.to_string())),
    }
}

/// `TO_TIMESTAMP(us / 1000000)` truncates to the second, which keeps the
/// hour of a non-negative timestamp.
fn hour(ts: &LExpr) -> Result<Expr, LowerError> {
    let us = match ts {
        LExpr::ToTimestamp(secs) => match &**secs {
            LExpr::Arith { op: ArithOp::Div, left, right, ty: LType::Int }
                if **right == LExpr::Lit(Literal::Int(MICROS_PER_SECOND)) =>
            {
                expr(left)?
            }
            _ => return Err(LowerError::Expr(ts.to_string())),
        },
        ts => micros(ts)?,
    };
    Ok(Expr::HourOfMicros(Box::new(us)))
}

/// `TIMESTAMP WITH TIME ZONE 'epoch' + INTERVAL '1 microsecond' * us`.
fn micros(ts: &LExpr) -> Result<Expr, LowerError> {
    let fail = || LowerError::Expr(ts.to_string());
    let LExpr::Arith { op: ArithOp::Add, left, right, .. } = ts else {
        return Err(fail());
    };
    let ((LExpr::Epoch, LExpr::Arith { op: ArithOp::Mul, left: unit, right: us, .. })
    | (LExpr::Arith { op: ArithOp::Mul, left: unit, right: us, .. }, LExpr::Epoch)) =
        (&**left, &**right)
    else {
        return Err(fail());
    };
    match (&**unit, &**us) {
        (LExpr::IntervalMicros(1), us) | (us, LExpr::IntervalMicros(1))
            if us.ty() == LType::Int =>
        {
            expr(us)
        }
        _ => Err(fail()),
    }
}

/// Folds a `->` chain ending in `->>` into the path from the document root.
fn path(e: &LExpr) -> Result<Path, LowerError> {
    match e {
        LExpr::Get { base, key, .. } => {
            let mut keys = path(base)?;
            keys.push(key.clone());
            Ok(keys)
        }
        LExpr::Column { index: 0, ty: LType::Json } => Ok(Vec::new()),
        other => Err(LowerError::Expr(other.to_string())),
    }
}

fn scalar(lit: &Literal) -> Scalar {
    match lit {
        Literal::Text(s) => Scalar::Str(s.clone()),
        Literal::Int(n) => Scalar::Int(*n),
        Literal::Bool(b) => Scalar::Bool(*b),
        Literal::Null => Scalar::Null,
    }
}

/// The plan's `Min` and `Max` are over `i64`.
fn agg(a: &LAgg) -> Result<Agg, LowerError> {
    let int = |e: &LExpr| match e.ty() {
        LType::Int | LType::Timestamptz => expr(e),
        _ => Err(LowerError::Agg(a.to_string())),
    };
    match a {
        LAgg::CountStar => Ok(Agg::CountStar),
        LAgg::CountDistinct(e) => Ok(Agg::CountDistinct(expr(e)?)),
        LAgg::Min(e) => Ok(Agg::Min(int(e)?)),
        LAgg::Max(e) => Ok(Agg::Max(int(e)?)),
        LAgg::Count(_) | LAgg::Sum(_) => Err(LowerError::Agg(a.to_string())),
    }
}

/// What a select expression's columns are: the aggregate's group keys then
/// its aggregates, or the table's own columns in a projection.
#[derive(Clone, Copy)]
enum Source {
    Groups(usize),
    Rows,
}

/// Lowers a select expression. In a projection, a JSON value is its
/// document's text, and any other expression is computed per row.
fn out(e: &LExpr, source: Source) -> Result<Out, LowerError> {
    let fail = || LowerError::Output(e.to_string());
    let both = |a: &LExpr, b: &LExpr| -> Result<Box<Out>, LowerError> {
        Ok(Box::new(Out::Sub(Box::new(out(a, source)?), Box::new(out(b, source)?))))
    };
    match (e, source) {
        (LExpr::Column { index, .. }, Source::Groups(groups)) if *index < groups => {
            Ok(Out::Group(*index))
        }
        (LExpr::Column { index, .. }, Source::Groups(groups)) => Ok(Out::Agg(index - groups)),
        (LExpr::Column { .. } | LExpr::Get { text: false, .. }, Source::Rows) => {
            path(e).map(Out::Document)
        }
        (LExpr::Arith { op: ArithOp::Sub, left, right, ty: LType::Int }, _) => {
            Ok(*both(left, right)?)
        }
        (LExpr::Arith { op: ArithOp::Div, left, right, ty: LType::Int }, _) => match &**right {
            LExpr::Lit(Literal::Int(k)) => Ok(Out::DivInt(Box::new(out(left, source)?), *k)),
            _ => Err(fail()),
        },
        // EXTRACT(EPOCH FROM a - b) * k is (a - b) microseconds over 1000000 / k.
        (LExpr::Arith { op: ArithOp::Mul, left, right, .. }, _) => match (&**left, &**right) {
            (
                LExpr::Extract { field: DateField::Epoch, expr: span },
                LExpr::Lit(Literal::Int(k)),
            ) if *k > 0 && MICROS_PER_SECOND % k == 0 => match &**span {
                LExpr::Arith { op: ArithOp::Sub, left: a, right: b, ty: LType::Interval } => {
                    Ok(Out::DivInt(both(a, b)?, MICROS_PER_SECOND / k))
                }
                _ => Err(fail()),
            },
            _ => Err(fail()),
        },
        (e, Source::Rows) => expr(e).map(Out::Expr),
        (_, Source::Groups(_)) => Err(fail()),
    }
}
