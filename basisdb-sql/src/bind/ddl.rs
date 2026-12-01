//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Binds `CREATE TABLE` and `DROP TABLE`.

use sqlparser::ast::helpers::stmt_create_table::CreateTableBuilder;
use sqlparser::ast::{
    ColumnDef, ColumnOption, ColumnOptionDef, CreateTable, DataType, ObjectName, ObjectType,
    PrimaryKeyConstraint, Statement,
};

use super::{ident_name, object_name};
use crate::catalog::{ColumnDesc, TableDesc};
use crate::error::{SqlError, unsupported};
use crate::logical::{Command, LType};

/// The longest name Postgres keeps without truncating.
const MAX_NAME: usize = 63;

pub(super) fn create(create: &CreateTable) -> Result<Command, SqlError> {
    // Only the name and columns may differ from a plain CREATE TABLE.
    let plain =
        CreateTableBuilder::new(create.name.clone()).columns(create.columns.clone()).build();
    if *create != plain {
        return Err(unsupported("CREATE TABLE clauses other than a column list"));
    }
    let name = check_table_name(&create.name)?;
    let mut columns = Vec::with_capacity(create.columns.len());
    let mut primary_key = None;
    for (index, def) in create.columns.iter().enumerate() {
        let (column, primary) = bind_column(def)?;
        if columns.iter().any(|c: &ColumnDesc| c.name == column.name) {
            return Err(SqlError::DuplicateColumn(column.name));
        }
        if primary {
            if primary_key.replace(index).is_some() {
                return Err(SqlError::InvalidTableDefinition(format!(
                    "Table {name} declares more than one primary key."
                )));
            }
            if !matches!(column.ty, LType::Int | LType::Text) {
                return Err(unsupported(format!("a primary key of type {}", column.ty)));
            }
        }
        columns.push(column);
    }
    let Some(primary_key) = primary_key else {
        return Err(unsupported("a table without a primary key"));
    };
    Ok(Command::CreateTable(TableDesc { name, columns, primary_key }))
}

pub(super) fn drop(statement: &Statement) -> Result<Command, SqlError> {
    let Statement::Drop {
        object_type,
        if_exists,
        names,
        cascade,
        restrict,
        purge,
        temporary,
        table,
    } = statement
    else {
        return Err(unsupported("this statement"));
    };
    if *object_type != ObjectType::Table
        || *if_exists
        || *cascade
        || *restrict
        || *purge
        || *temporary
        || table.is_some()
    {
        return Err(unsupported(format!("the statement {statement}")));
    }
    let [name] = names.as_slice() else {
        return Err(unsupported("dropping more than one table"));
    };
    Ok(Command::DropTable { name: object_name(name)? })
}

/// A table name keys its rows, so it is limited to what needs no escaping.
fn check_table_name(name: &ObjectName) -> Result<String, SqlError> {
    let name = object_name(name)?;
    let mut chars = name.chars();
    let first = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    let rest = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !first || !rest || name.len() > MAX_NAME {
        return Err(SqlError::InvalidName(name));
    }
    Ok(name)
}

/// A column and whether it is the primary key, which implies NOT NULL.
fn bind_column(def: &ColumnDef) -> Result<(ColumnDesc, bool), SqlError> {
    let ty = match &def.data_type {
        DataType::BigInt(None)
        | DataType::Int(None)
        | DataType::Integer(None)
        | DataType::Int8(None) => LType::Int,
        DataType::Text | DataType::Varchar(None) => LType::Text,
        DataType::Boolean | DataType::Bool => LType::Bool,
        other => return Err(unsupported(format!("the column type {other}"))),
    };
    let mut not_null = false;
    let mut primary = false;
    for ColumnOptionDef { name, option } in &def.options {
        if name.is_some() {
            return Err(unsupported("named column constraints"));
        }
        match option {
            ColumnOption::NotNull => not_null = true,
            ColumnOption::Null => {}
            ColumnOption::PrimaryKey(PrimaryKeyConstraint {
                name: None,
                index_name: None,
                index_type: None,
                columns,
                include,
                index_options,
                characteristics: None,
            }) if columns.is_empty() && include.is_empty() && index_options.is_empty() => {
                primary = true;
                not_null = true;
            }
            other => return Err(unsupported(format!("the column option {other}"))),
        }
    }
    Ok((ColumnDesc { name: ident_name(&def.name), ty, not_null }, primary))
}
