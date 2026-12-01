//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Runs one statement to its result.
//!
//! A query over an ingested document table runs on the columnar plan. Every
//! other statement reads one snapshot of the KV store: a query runs on the
//! row engine, and a write commits one transaction.

use std::cell::Cell;
use std::collections::BTreeSet;

use basisdb_columnar::exec::execute as execute_plan;
use basisdb_columnar::plan::Scalar;
use basisdb_mvcc::{OrderedF64, SharedPin, Value};
use sqlparser::ast::Statement;

use crate::catalog::TableSchema;
use crate::kv::Kv;
use crate::logical::{Command, LType, Logical};
use crate::rows::{self, RowError};
use crate::serve::{Catalog, ServeError};
use crate::write::{self, Plan};
use crate::{Error, bind, lower};

/// What a statement returns.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Rows { columns: Vec<(String, LType)>, rows: Vec<Vec<Value>> },
    Affected { tag: Tag, rows: u64 },
    Done { tag: Tag },
}

/// The command a write completes, as Postgres names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    Insert,
    Update,
    Delete,
    CreateTable,
    DropTable,
}

pub async fn execute<D: Catalog + Kv>(db: &D, statement: &Statement) -> Result<Output, ServeError> {
    let documents = db.tables().await?;
    // A document query needs no KV snapshot, which a node may not be able to take.
    let document = |name: &str| documents.contains(name).then_some(TableSchema::Documents);
    if let Ok(Command::Query(logical)) = bind(statement, &document) {
        return run_document_query(db, &logical).await;
    }
    let pin = db.snapshot().await?;
    let command = bind_at(statement, &pin, &documents)?;
    let mut plan = Plan::new(&pin);
    let output = match command {
        Command::Query(logical) => return run_row_query(&mut plan, &logical),
        Command::CreateTable(desc) => {
            write::create(&mut plan, &desc, &documents)?;
            Output::Done { tag: Tag::CreateTable }
        }
        Command::DropTable { name } => {
            write::drop(&mut plan, &name)?;
            Output::Done { tag: Tag::DropTable }
        }
        Command::Insert { table, rows } => {
            Output::Affected { tag: Tag::Insert, rows: write::insert(&mut plan, &table, &rows)? }
        }
        Command::Update { table, sets, filter } => Output::Affected {
            tag: Tag::Update,
            rows: write::update(&mut plan, &table, &sets, filter.as_ref())?,
        },
        Command::Delete { table, filter } => Output::Affected {
            tag: Tag::Delete,
            rows: write::delete(&mut plan, &table, filter.as_ref())?,
        },
    };
    if let Some(txn) = plan.into_txn()
        && !db.commit(txn).await?
    {
        return Err(RowError::Conflict.into());
    }
    Ok(output)
}

/// Binds `statement` against the row tables `pin` holds and the document
/// tables named in `documents`.
fn bind_at(
    statement: &Statement,
    pin: &SharedPin,
    documents: &BTreeSet<String>,
) -> Result<Command, ServeError> {
    let failure = Cell::new(None);
    let lookup = |name: &str| match Plan::new(pin).describe(name) {
        Ok(Some(desc)) => Some(TableSchema::Rows(desc)),
        Ok(None) => documents.contains(name).then_some(TableSchema::Documents),
        Err(e) => {
            failure.set(Some(e));
            None
        }
    };
    let command = bind(statement, &lookup);
    if let Some(e) = failure.take() {
        return Err(e.into());
    }
    Ok(command.map_err(Error::from)?)
}

fn output_columns(logical: &Logical) -> Vec<(String, LType)> {
    logical.columns().iter().map(|(name, e)| (name.clone(), e.ty())).collect()
}

fn run_row_query(plan: &mut Plan<'_>, logical: &Logical) -> Result<Output, ServeError> {
    let desc = plan.require_table(logical.table())?;
    let rows = plan.read(&desc, logical.scan_filter())?.into_iter().map(|(_, row)| row).collect();
    Ok(Output::Rows { columns: output_columns(logical), rows: rows::run(logical, rows)? })
}

async fn run_document_query<D: Catalog>(db: &D, logical: &Logical) -> Result<Output, ServeError> {
    let plan = lower(logical).map_err(Error::from)?;
    let segments = db.scan(logical.table()).await?;
    let table = tokio::task::spawn_blocking(move || execute_plan(&plan, &segments)).await??;
    let rows =
        table.rows.into_iter().map(|row| row.into_iter().map(scalar_to_value).collect()).collect();
    Ok(Output::Rows { columns: output_columns(logical), rows })
}

fn scalar_to_value(scalar: Scalar) -> Value {
    match scalar {
        Scalar::Null => Value::Null,
        Scalar::Bool(b) => Value::Bool(b),
        Scalar::Int(n) => Value::Int(n),
        Scalar::Float(x) => Value::Float(OrderedF64::new(x)),
        Scalar::Str(s) => Value::Str(s),
    }
}
