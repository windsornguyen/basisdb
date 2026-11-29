//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Binds scalar expressions with Postgres typing.

use sqlparser::ast::{
    BinaryOperator, CastKind, DataType, DateTimeField, DuplicateTreatment, Expr, ExtractSyntax,
    Function, FunctionArg, FunctionArgExpr, FunctionArgumentList, FunctionArguments, Ident,
    InTarget, Interval, TimezoneInfo, TypedString, Value,
};

use super::{COLUMNS, ident_name, object_name, reject};
use crate::error::{SqlError, unsupported};
use crate::logical::{ArithOp, DateField, LAgg, LExpr, LType, Literal};

/// Binds scalar expressions. Aggregate calls are allowed only when `aggs`
/// collects them; each becomes a slot column past the table's columns.
pub(super) struct Exprs<'a> {
    aggs: Option<&'a mut Vec<LAgg>>,
    clause: &'static str,
}

impl<'a> Exprs<'a> {
    pub(super) fn row(clause: &'static str) -> Self {
        Self { aggs: None, clause }
    }

    pub(super) fn grouped(aggs: &'a mut Vec<LAgg>) -> Self {
        Self { aggs: Some(aggs), clause: "" }
    }

    pub(super) fn bind(&mut self, expr: &Expr) -> Result<LExpr, SqlError> {
        match expr {
            Expr::Identifier(id) => column(id),
            Expr::Nested(inner) => self.bind(inner),
            Expr::Value(v) => literal(&v.value).map(LExpr::Lit),
            Expr::BinaryOp { left, op, right } => self.binary(left, op, right),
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
            Expr::In { expr, target: InTarget::List(items), negated: false, global: false } => {
                self.in_list(expr, items)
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
        let arith = match op {
            BinaryOperator::Eq => return eq(l, r),
            BinaryOperator::And => return and(l, r),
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
            .map(|item| match item {
                Expr::Value(v) => literal(&v.value),
                other => Err(unsupported(format!("IN with the item {other}"))),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(lit) = list.iter().find(|lit| LExpr::Lit((*lit).clone()).ty() != expr.ty()) {
            let ty = LExpr::Lit(lit.clone()).ty();
            return Err(SqlError::Operator {
                operator: "IN".into(),
                operands: format!("{} and {ty}", expr.ty()),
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
        let arg = |e: &Expr| Exprs::row("aggregate function arguments").bind(e);
        match (name.as_str(), distinct, args.as_slice()) {
            ("count", false, [FunctionArgExpr::Wildcard]) => self.aggregate(LAgg::CountStar),
            ("count", true, [FunctionArgExpr::Expr(e)]) => {
                let agg = LAgg::CountDistinct(arg(e)?);
                self.aggregate(agg)
            }
            ("min", false, [FunctionArgExpr::Expr(e)]) => {
                let agg = LAgg::Min(arg(e)?);
                self.aggregate(agg)
            }
            ("max", false, [FunctionArgExpr::Expr(e)]) => {
                let agg = LAgg::Max(arg(e)?);
                self.aggregate(agg)
            }
            ("to_timestamp", false, [FunctionArgExpr::Expr(e)]) => match self.bind(e)? {
                e if matches!(e.ty(), LType::Int | LType::Numeric) => {
                    Ok(LExpr::ToTimestamp(Box::new(e)))
                }
                e => Err(unsupported(format!("to_timestamp({})", e.ty()))),
            },
            _ => Err(unsupported(format!("the function call {func}"))),
        }
    }

    fn aggregate(&mut self, agg: LAgg) -> Result<LExpr, SqlError> {
        let Some(aggs) = self.aggs.as_deref_mut() else {
            return Err(SqlError::AggregateNotAllowed(self.clause));
        };
        let ty = agg.ty();
        let index = aggs.iter().position(|a| *a == agg).unwrap_or_else(|| {
            aggs.push(agg);
            aggs.len() - 1
        });
        Ok(LExpr::Column { index: COLUMNS.len() + index, ty })
    }
}

fn arith_type(op: ArithOp, l: LType, r: LType) -> Option<LType> {
    use LType::{Int, Interval, Numeric, Timestamptz};
    match (op, l, r) {
        (_, Int, Int) => Some(Int),
        (_, Int | Numeric, Int | Numeric) => Some(Numeric),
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

fn eq(l: LExpr, r: LExpr) -> Result<LExpr, SqlError> {
    let numeric = |ty| matches!(ty, LType::Int | LType::Numeric);
    let comparable =
        (l.ty() == r.ty() && l.ty() != LType::Json) || (numeric(l.ty()) && numeric(r.ty()));
    if !comparable {
        return Err(SqlError::Operator {
            operator: "=".into(),
            operands: format!("{} and {}", l.ty(), r.ty()),
        });
    }
    Ok(LExpr::Eq(Box::new(l), Box::new(r)))
}

fn and(l: LExpr, r: LExpr) -> Result<LExpr, SqlError> {
    boolean("AND", &l)?;
    boolean("AND", &r)?;
    let mut items = Vec::new();
    for e in [l, r] {
        match e {
            LExpr::And(inner) => items.extend(inner),
            e => items.push(e),
        }
    }
    Ok(LExpr::And(items))
}

pub(super) fn boolean(clause: &'static str, e: &LExpr) -> Result<(), SqlError> {
    match e.ty() {
        LType::Bool => Ok(()),
        ty => Err(SqlError::NotBoolean { clause, ty }),
    }
}

pub(super) fn column(id: &Ident) -> Result<LExpr, SqlError> {
    let name = ident_name(id);
    COLUMNS
        .iter()
        .position(|(n, _)| *n == name)
        .map(|index| LExpr::Column { index, ty: COLUMNS[index].1 })
        .ok_or(SqlError::UnknownColumn(name))
}

fn literal(value: &Value) -> Result<Literal, SqlError> {
    match value {
        Value::SingleQuotedString(s) => Ok(Literal::Text(s.clone())),
        Value::Number(n, false) => {
            n.parse().map(Literal::Int).map_err(|_| unsupported(format!("the number {n}")))
        }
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
