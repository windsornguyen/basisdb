//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Binds a parsed statement to the logical IR against the tables `lookup`
//! names.
//!
//! Every AST field the binder does not read is checked to be at its default,
//! so syntax it does not understand is refused instead of ignored.

use sqlparser::ast::{Expr, Ident, ObjectName, ObjectNamePart, Statement};

use crate::catalog::TableSchema;
use crate::error::{SqlError, unsupported};
use crate::logical::Command;

mod ddl;
mod dml;
mod expr;
mod query;

/// Resolves a table name to its schema, or `None` when no such table exists.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<TableSchema>;

/// Binds `statement`, resolving the tables it names through `lookup`.
pub fn bind(statement: &Statement, lookup: Lookup<'_>) -> Result<Command, SqlError> {
    match statement {
        Statement::Query(query) => query::bind(query, lookup).map(Command::Query),
        Statement::CreateTable(create) => ddl::create(create),
        Statement::Drop { .. } => ddl::drop(statement),
        Statement::Insert(insert) => dml::insert(insert, lookup),
        Statement::Update(update) => dml::update(update, lookup),
        Statement::Delete(delete) => dml::delete(delete, lookup),
        _ => Err(unsupported("this statement")),
    }
}

/// The schema of the table `name` names.
fn table(name: &ObjectName, lookup: Lookup<'_>) -> Result<(String, TableSchema), SqlError> {
    let table = object_name(name)?;
    let schema = lookup(&table).ok_or_else(|| SqlError::UnknownTable(table.clone()))?;
    Ok((table, schema))
}

/// The row table `name` names. Document tables take no writes.
fn row_table(name: &ObjectName, lookup: Lookup<'_>) -> Result<crate::catalog::TableDesc, SqlError> {
    match table(name, lookup)? {
        (_, TableSchema::Rows(desc)) => Ok(desc),
        (table, TableSchema::Documents) => {
            Err(unsupported(format!("writes to the document table {table}")))
        }
    }
}

fn object_name(name: &ObjectName) -> Result<String, SqlError> {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(id)] => Ok(ident_name(id)),
        _ => Err(unsupported(format!("the qualified name {name}"))),
    }
}

/// Postgres folds unquoted identifiers to lower case.
fn ident_name(id: &Ident) -> String {
    match id.quote_style {
        None => id.value.to_lowercase(),
        Some(_) => id.value.clone(),
    }
}

/// The name Postgres gives an unaliased select item.
fn column_name(expr: &Expr) -> String {
    match expr {
        Expr::Identifier(id) => ident_name(id),
        Expr::Nested(inner) => column_name(inner),
        Expr::Function(func) => match func.name.0.last() {
            Some(ObjectNamePart::Identifier(id)) => ident_name(id),
            _ => "?column?".into(),
        },
        Expr::Extract { .. } => "extract".into(),
        Expr::Case { .. } => "case".into(),
        Expr::Cast { expr, .. } => match column_name(expr) {
            name if name == "?column?" => "int8".into(),
            name => name,
        },
        _ => "?column?".into(),
    }
}

fn reject(checks: &[(bool, &str)]) -> Result<(), SqlError> {
    match checks.iter().find(|(present, _)| *present) {
        Some((_, construct)) => Err(unsupported(*construct)),
        None => Ok(()),
    }
}
