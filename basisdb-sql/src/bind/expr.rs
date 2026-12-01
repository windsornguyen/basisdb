//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Binds scalar expressions with Postgres typing.

use sqlparser::ast::{
    BinaryOperator, CaseWhen, CastKind, DataType, DateTimeField, DuplicateTreatment, Expr,
    ExtractSyntax, Function, FunctionArg, FunctionArgExpr, FunctionArgumentList, FunctionArguments,
    Ident, InTarget, Interval, TimezoneInfo, TypedString, UnaryOperator, Value,
};

use super::{ident_name, object_name, reject};
use crate::error::{SqlError, unsupported};
use crate::logical::{ArithOp, CmpOp, DateField, LAgg, LExpr, LType, Literal};

/// Binds scalar expressions over `columns`. Aggregate calls are allowed only
/// when `aggs` collects them. Each becomes a slot column past the columns.
pub(super) struct Exprs<'a> {
    columns: &'a [(String, LType)],
    aggs: Option<&'a mut Vec<LAgg>>,
    clause: &'static str,
}

impl<'a> Exprs<'a> {
    pub(super) fn row(columns: &'a [(String, LType)], clause: &'static str) -> Self {
        Self { columns, aggs: None, clause }
    }

    pub(super) fn grouped(columns: &'a [(String, LType)], aggs: &'a mut Vec<LAgg>) -> Self {
        Self { columns, aggs: Some(aggs), clause: "" }
    }

    pub(super) fn bind(&mut self, expr: &Expr) -> Result<LExpr, SqlError> {
        match expr {
            Expr::Identifier(id) => column(self.columns, id),
            Expr::Nested(inner) => self.bind(inner),
            Expr::Value(v) => literal(&v.value).map(LExpr::Lit),
            Expr::BinaryOp { left, op, right } => self.binary(left, op, right),
            Expr::UnaryOp { op: UnaryOperator::Not, expr } => {
                let e = self.bind(expr)?;
                boolean("NOT", &e)?;
                Ok(LExpr::Not(Box::new(e)))
            }
            Expr::UnaryOp { op: UnaryOperator::Minus, expr } => negate(self.bind(expr)?),
            Expr::IsNull(e) => Ok(LExpr::IsNull { expr: Box::new(self.bind(e)?), negated: false }),
            Expr::IsNotNull(e) => {
                Ok(LExpr::IsNull { expr: Box::new(self.bind(e)?), negated: true })
            }
            Expr::Case { case_token: _, end_token: _, operand: None, conditions, else_result } => {
                self.case(conditions, else_result.as_deref())
            }
            Expr::Cast {
                kind: CastKind::DoubleColon | CastKind::Cast,
                expr,
                data_type: DataType::BigInt(None) | DataType::Int8(None),
                format: None,
            } => match self.bind(expr)? {
                e if matches!(e.ty(), LType::Text | LType::Int | LType::Numeric) => {
                    Ok(LExpr::CastInt(Box::new(e)))
                }
                e => Err(unsupported(format!("casting {} to bigint", e.ty()))),
            },
            Expr::Extract { field, syntax: ExtractSyntax::From, expr } => self.extract(field, expr),
            Expr::TypedString(typed) => epoch(typed),
            Expr::Interval(interval) => interval_micros(interval),
            Expr::Function(func) => self.function(func),
            Expr::In { expr, target: InTarget::List(items), negated, global: false } => {
                let list = self.in_list(expr, items)?;
                Ok(if *negated { LExpr::Not(Box::new(list)) } else { list })
            }
            other => Err(unsupported(format!("the expression {other}"))),
        }
    }

    fn binary(
        &mut self,
        left: &Expr,
        op: &BinaryOperator,
        right: &Expr,
    ) -> Result<LExpr, SqlError> {
        if let BinaryOperator::Arrow | BinaryOperator::LongArrow = op {
            return self.get(left, *op == BinaryOperator::LongArrow, right);
        }
        let (l, r) = (self.bind(left)?, self.bind(right)?);
        let cmp = |op| cmp(op, l.clone(), r.clone());
        let arith = match op {
            BinaryOperator::Eq => return cmp(CmpOp::Eq),
            BinaryOperator::NotEq => return cmp(CmpOp::Ne),
            BinaryOperator::Lt => return cmp(CmpOp::Lt),
            BinaryOperator::LtEq => return cmp(CmpOp::Le),
            BinaryOperator::Gt => return cmp(CmpOp::Gt),
            BinaryOperator::GtEq => return cmp(CmpOp::Ge),
            BinaryOperator::And => return logic("AND", l, r, LExpr::And),
            BinaryOperator::Or => return logic("OR", l, r, LExpr::Or),
            BinaryOperator::Plus => ArithOp::Add,
            BinaryOperator::Minus => ArithOp::Sub,
            BinaryOperator::Multiply => ArithOp::Mul,
            BinaryOperator::Divide => ArithOp::Div,
            other => return Err(unsupported(format!("the operator {other}"))),
        };
        let ty = arith_type(arith, l.ty(), r.ty()).ok_or_else(|| {
            unsupported(format!("the operator {op} on {} and {}", l.ty(), r.ty()))
        })?;
        Ok(LExpr::Arith { op: arith, left: Box::new(l), right: Box::new(r), ty })
    }

    fn get(&mut self, left: &Expr, text: bool, right: &Expr) -> Result<LExpr, SqlError> {
        let base = self.bind(left)?;
        let operator = if text { "->>" } else { "->" };
        if base.ty() != LType::Json {
            return Err(SqlError::Operator {
                operator: operator.into(),
                operands: base.ty().to_string(),
            });
        }
        let Expr::Value(v) = right else {
            return Err(unsupported(format!("{operator} with a key other than a string literal")));
        };
        let Value::SingleQuotedString(key) = &v.value else {
            return Err(unsupported(format!("{operator} with a key other than a string literal")));
        };
        Ok(LExpr::Get { base: Box::new(base), key: key.clone(), text })
    }

    fn case(
        &mut self,
        conditions: &[CaseWhen],
        otherwise: Option<&Expr>,
    ) -> Result<LExpr, SqlError> {
        let mut arms = Vec::with_capacity(conditions.len());
        let mut ty = LType::Unknown;
        for CaseWhen { condition, result } in conditions {
            let when = self.bind(condition)?;
            boolean("CASE", &when)?;
            let then = self.bind(result)?;
            ty = unify("CASE", ty, then.ty())?;
            arms.push((when, then));
        }
        let otherwise = otherwise.map(|e| self.bind(e)).transpose()?;
        if let Some(e) = &otherwise {
            ty = unify("CASE", ty, e.ty())?;
        }
        Ok(LExpr::Case { arms, otherwise: otherwise.map(Box::new), ty })
    }

    fn extract(&mut self, field: &DateTimeField, expr: &Expr) -> Result<LExpr, SqlError> {
        let expr = self.bind(expr)?;
        let field = match (field, expr.ty()) {
            (DateTimeField::Hour, LType::Timestamptz) => DateField::Hour,
            (DateTimeField::Epoch, LType::Timestamptz | LType::Interval) => DateField::Epoch,
            (field, ty) => return Err(unsupported(format!("EXTRACT({field} FROM {ty})"))),
        };
        Ok(LExpr::Extract { field, expr: Box::new(expr) })
    }

    fn in_list(&mut self, expr: &Expr, items: &[Expr]) -> Result<LExpr, SqlError> {
        let expr = self.bind(expr)?;
        let list = items
            .iter()
            .map(|item| match self.bind(item)? {
                LExpr::Lit(lit) => Ok(lit),
                other => Err(unsupported(format!("IN with the item {other}"))),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(lit) = list.iter().find(|lit| !is_compatible(lit.ty(), expr.ty())) {
            return Err(SqlError::Operator {
                operator: "IN".into(),
                operands: format!("{} and {}", expr.ty(), lit.ty()),
            });
        }
        Ok(LExpr::In(Box::new(expr), list))
    }

    fn function(&mut self, func: &Function) -> Result<LExpr, SqlError> {
        let Function {
            name,
            uses_odbc_syntax,
            parameters,
            args,
            within_group,
            filter,
            null_treatment,
            over,
        } = func;
        reject(&[
            (over.is_some(), "window functions"),
            (*uses_odbc_syntax, "ODBC function syntax"),
            (!matches!(parameters, FunctionArguments::None), "parametric functions"),
            (!within_group.is_empty(), "WITHIN GROUP"),
            (filter.is_some(), "FILTER"),
            (null_treatment.is_some(), "IGNORE NULLS and RESPECT NULLS"),
        ])?;
        let FunctionArguments::List(FunctionArgumentList { duplicate_treatment, args, clauses }) =
            args
        else {
            return Err(unsupported(format!("the function call {func}")));
        };
        let args = args
            .iter()
            .map(|arg| match arg {
                FunctionArg::Unnamed(arg) => Ok(arg),
                _ => Err(unsupported("named function arguments")),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let distinct = matches!(duplicate_treatment, Some(DuplicateTreatment::Distinct));
        let name = object_name(name)?;
        if !clauses.is_empty() {
            return Err(unsupported(format!("the function call {func}")));
        }
        let columns = self.columns;
        let arg = |e: &Expr| Exprs::row(columns, "aggregate function arguments").bind(e);
        let agg = match (name.as_str(), distinct, args.as_slice()) {
            ("count", false, [FunctionArgExpr::Wildcard]) => LAgg::CountStar,
            ("count", false, [FunctionArgExpr::Expr(e)]) => LAgg::Count(arg(e)?),
            ("count", true, [FunctionArgExpr::Expr(e)]) => LAgg::CountDistinct(arg(e)?),
            ("sum", false, [FunctionArgExpr::Expr(e)]) => match arg(e)? {
                e if e.ty() == LType::Int => LAgg::Sum(e),
                e => return Err(unsupported(format!("sum({})", e.ty()))),
            },
            ("min", false, [FunctionArgExpr::Expr(e)]) => LAgg::Min(arg(e)?),
            ("max", false, [FunctionArgExpr::Expr(e)]) => LAgg::Max(arg(e)?),
            ("to_timestamp", false, [FunctionArgExpr::Expr(e)]) => {
                return match self.bind(e)? {
                    e if matches!(e.ty(), LType::Int | LType::Numeric) => {
                        Ok(LExpr::ToTimestamp(Box::new(e)))
                    }
                    e => Err(unsupported(format!("to_timestamp({})", e.ty()))),
                };
            }
            _ => return Err(unsupported(format!("the function call {func}"))),
        };
        self.aggregate(agg)
    }

    fn aggregate(&mut self, agg: LAgg) -> Result<LExpr, SqlError> {
        let width = self.columns.len();
        let Some(aggs) = self.aggs.as_deref_mut() else {
            return Err(SqlError::AggregateNotAllowed(self.clause));
        };
        let ty = agg.ty();
        let index = aggs.iter().position(|a| *a == agg).unwrap_or_else(|| {
            aggs.push(agg);
            aggs.len() - 1
        });
        Ok(LExpr::Column { index: width + index, ty })
    }
}

fn is_numeric(ty: LType) -> bool {
    matches!(ty, LType::Int | LType::Numeric)
}

/// Whether two types compare: equal, both numeric, or one an untyped NULL.
fn is_compatible(a: LType, b: LType) -> bool {
    a == b || a == LType::Unknown || b == LType::Unknown || (is_numeric(a) && is_numeric(b))
}

/// The type of a CASE whose branches so far have type `acc` and whose next
/// branch has type `next`.
fn unify(clause: &'static str, acc: LType, next: LType) -> Result<LType, SqlError> {
    match (acc, next) {
        (LType::Unknown, ty) | (ty, LType::Unknown) => Ok(ty),
        (a, b) if a == b => Ok(a),
        (a, b) if is_numeric(a) && is_numeric(b) => Ok(LType::Numeric),
        (a, b) => {
            Err(SqlError::Operator { operator: clause.into(), operands: format!("{a} and {b}") })
        }
    }
}

fn arith_type(op: ArithOp, l: LType, r: LType) -> Option<LType> {
    use LType::{Int, Interval, Numeric, Timestamptz, Unknown};
    match (op, l, r) {
        (_, Int, Int | Unknown) | (_, Unknown, Int) => Some(Int),
        (_, Int | Numeric | Unknown, Int | Numeric | Unknown) if l != r || l == Numeric => {
            Some(Numeric)
        }
        (ArithOp::Add, Timestamptz, Interval) | (ArithOp::Add, Interval, Timestamptz) => {
            Some(Timestamptz)
        }
        (ArithOp::Sub, Timestamptz, Timestamptz) => Some(Interval),
        (ArithOp::Mul, Interval, Int | Numeric) | (ArithOp::Mul, Int | Numeric, Interval) => {
            Some(Interval)
        }
        _ => None,
    }
}

/// A minus sign on a number literal is part of the literal, as Postgres reads it.
fn negate(e: LExpr) -> Result<LExpr, SqlError> {
    match e {
        LExpr::Lit(Literal::Int(n)) => n
            .checked_neg()
            .map(|n| LExpr::Lit(Literal::Int(n)))
            .ok_or_else(|| unsupported(format!("the number -{n}"))),
        e if is_numeric(e.ty()) || e.ty() == LType::Unknown => Ok(LExpr::Neg(Box::new(e))),
        e => Err(SqlError::Operator { operator: "-".into(), operands: e.ty().to_string() }),
    }
}

fn cmp(op: CmpOp, l: LExpr, r: LExpr) -> Result<LExpr, SqlError> {
    if !is_compatible(l.ty(), r.ty()) || l.ty() == LType::Json {
        return Err(SqlError::Operator {
            operator: op.to_string(),
            operands: format!("{} and {}", l.ty(), r.ty()),
        });
    }
    Ok(LExpr::Cmp { op, left: Box::new(l), right: Box::new(r) })
}

/// `AND` and `OR` flatten nested runs of themselves.
fn logic(
    clause: &'static str,
    l: LExpr,
    r: LExpr,
    make: fn(Vec<LExpr>) -> LExpr,
) -> Result<LExpr, SqlError> {
    boolean(clause, &l)?;
    boolean(clause, &r)?;
    let mut items = Vec::new();
    for e in [l, r] {
        match (clause, e) {
            ("AND", LExpr::And(inner)) | ("OR", LExpr::Or(inner)) => items.extend(inner),
            (_, e) => items.push(e),
        }
    }
    Ok(make(items))
}

/// A NULL is a boolean of unknown truth wherever a boolean is required.
pub(super) fn boolean(clause: &'static str, e: &LExpr) -> Result<(), SqlError> {
    match e.ty() {
        LType::Bool | LType::Unknown => Ok(()),
        ty => Err(SqlError::NotBoolean { clause, ty }),
    }
}

pub(super) fn column(columns: &[(String, LType)], id: &Ident) -> Result<LExpr, SqlError> {
    let name = ident_name(id);
    columns
        .iter()
        .position(|(n, _)| *n == name)
        .map(|index| LExpr::Column { index, ty: columns[index].1 })
        .ok_or(SqlError::UnknownColumn(name))
}

fn literal(value: &Value) -> Result<Literal, SqlError> {
    match value {
        Value::SingleQuotedString(s) => Ok(Literal::Text(s.clone())),
        Value::Number(n, false) => {
            n.parse().map(Literal::Int).map_err(|_| unsupported(format!("the number {n}")))
        }
        Value::Boolean(b) => Ok(Literal::Bool(*b)),
        Value::Null => Ok(Literal::Null),
        other => Err(unsupported(format!("the literal {other}"))),
    }
}

fn epoch(typed: &TypedString) -> Result<LExpr, SqlError> {
    let TypedString { data_type, value, uses_odbc_syntax } = typed;
    let timestamptz = matches!(
        data_type,
        DataType::Timestamp(None, TimezoneInfo::WithTimeZone | TimezoneInfo::Tz)
    );
    match &value.value {
        Value::SingleQuotedString(s) if timestamptz && !uses_odbc_syntax && s == "epoch" => {
            Ok(LExpr::Epoch)
        }
        _ => Err(unsupported(format!("the literal {typed}"))),
    }
}

fn interval_micros(interval: &Interval) -> Result<LExpr, SqlError> {
    let Interval {
        value,
        leading_field: None,
        leading_precision: None,
        last_field: None,
        fractional_seconds_precision: None,
    } = interval
    else {
        return Err(unsupported(format!("the interval {interval}")));
    };
    let Expr::Value(v) = value.as_ref() else {
        return Err(unsupported(format!("the interval {interval}")));
    };
    let Value::SingleQuotedString(s) = &v.value else {
        return Err(unsupported(format!("the interval {interval}")));
    };
    match s.split_whitespace().collect::<Vec<_>>().as_slice() {
        [n, "microsecond" | "microseconds"] => n
            .parse()
            .map(LExpr::IntervalMicros)
            .map_err(|_| unsupported(format!("the interval {interval}"))),
        _ => Err(unsupported(format!("the interval {interval}"))),
    }
}
