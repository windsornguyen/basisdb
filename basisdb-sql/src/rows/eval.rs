//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Scalar expressions over one row, in Postgres's three-valued logic: a
//! boolean is `Bool` or `Null`, and NULL in gives NULL out.

use std::cmp::Ordering;

use basisdb_mvcc::Value;

use super::RowError;
use crate::logical::{ArithOp, CmpOp, LExpr, Literal};

pub(crate) fn eval(expr: &LExpr, row: &[Value]) -> Result<Value, RowError> {
    match expr {
        LExpr::Column { index, .. } => Ok(row[*index].clone()),
        LExpr::Lit(lit) => Ok(to_value(lit)),
        LExpr::Arith { op, left, right, .. } => {
            compute_arith(*op, &eval(left, row)?, &eval(right, row)?)
        }
        LExpr::Neg(e) => match eval(e, row)? {
            Value::Int(n) => n.checked_neg().map(Value::Int).ok_or_else(|| overflow(expr)),
            _ => Ok(Value::Null),
        },
        LExpr::Cmp { op, left, right } => {
            let (a, b) = (eval(left, row)?, eval(right, row)?);
            if a == Value::Null || b == Value::Null {
                return Ok(Value::Null);
            }
            Ok(Value::Bool(satisfies(*op, a.cmp(&b))))
        }
        LExpr::And(items) => fold_kleene(items, row, false),
        LExpr::Or(items) => fold_kleene(items, row, true),
        LExpr::Not(e) => Ok(match eval(e, row)? {
            Value::Bool(b) => Value::Bool(!b),
            _ => Value::Null,
        }),
        LExpr::IsNull { expr, negated } => {
            Ok(Value::Bool((eval(expr, row)? == Value::Null) != *negated))
        }
        LExpr::In(e, list) => {
            let value = eval(e, row)?;
            if value == Value::Null {
                return Ok(Value::Null);
            }
            let items: Vec<Value> = list.iter().map(to_value).collect();
            if items.contains(&value) {
                Ok(Value::Bool(true))
            } else if items.contains(&Value::Null) {
                Ok(Value::Null)
            } else {
                Ok(Value::Bool(false))
            }
        }
        LExpr::Case { arms, otherwise, .. } => {
            for (when, then) in arms {
                if eval(when, row)? == Value::Bool(true) {
                    return eval(then, row);
                }
            }
            otherwise.as_ref().map_or(Ok(Value::Null), |e| eval(e, row))
        }
        LExpr::CastInt(e) => match eval(e, row)? {
            Value::Str(s) => {
                s.trim().parse().map(Value::Int).map_err(|_| RowError::InvalidInteger(s))
            }
            other => Ok(other),
        },
        LExpr::Get { .. }
        | LExpr::Epoch
        | LExpr::IntervalMicros(_)
        | LExpr::ToTimestamp(_)
        | LExpr::Extract { .. } => Err(RowError::Unsupported(expr.to_string())),
    }
}

pub(crate) fn to_value(lit: &Literal) -> Value {
    match lit {
        Literal::Text(s) => Value::Str(s.clone()),
        Literal::Int(n) => Value::Int(*n),
        Literal::Bool(b) => Value::Bool(*b),
        Literal::Null => Value::Null,
    }
}

fn overflow(expr: &LExpr) -> RowError {
    RowError::Overflow(expr.to_string())
}

fn satisfies(op: CmpOp, ordering: Ordering) -> bool {
    match op {
        CmpOp::Eq => ordering == Ordering::Equal,
        CmpOp::Ne => ordering != Ordering::Equal,
        CmpOp::Lt => ordering == Ordering::Less,
        CmpOp::Le => ordering != Ordering::Greater,
        CmpOp::Gt => ordering == Ordering::Greater,
        CmpOp::Ge => ordering != Ordering::Less,
    }
}

/// `AND` is false if any item is, and `OR` true if any item is. Otherwise a NULL
/// item makes the whole NULL. `decisive` is the value that settles it.
fn fold_kleene(items: &[LExpr], row: &[Value], decisive: bool) -> Result<Value, RowError> {
    let mut unknown = false;
    for item in items {
        match eval(item, row)? {
            Value::Bool(b) if b == decisive => return Ok(Value::Bool(decisive)),
            Value::Bool(_) => {}
            _ => unknown = true,
        }
    }
    Ok(if unknown { Value::Null } else { Value::Bool(!decisive) })
}

/// Integer arithmetic that errors where Postgres's bigint does.
fn compute_arith(op: ArithOp, a: &Value, b: &Value) -> Result<Value, RowError> {
    let (&Value::Int(x), &Value::Int(y)) = (a, b) else {
        return Ok(Value::Null);
    };
    let result = match op {
        ArithOp::Add => x.checked_add(y),
        ArithOp::Sub => x.checked_sub(y),
        ArithOp::Mul => x.checked_mul(y),
        ArithOp::Div if y == 0 => return Err(RowError::DivisionByZero),
        ArithOp::Div => x.checked_div(y),
    };
    result.map(Value::Int).ok_or_else(|| {
        let symbol = match op {
            ArithOp::Add => "+",
            ArithOp::Sub => "-",
            ArithOp::Mul => "*",
            ArithOp::Div => "/",
        };
        RowError::Overflow(format!("{x} {symbol} {y}"))
    })
}
