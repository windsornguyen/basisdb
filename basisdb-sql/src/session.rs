//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Runs one statement to its result.
//!
//! A query over an ingested document table runs on the columnar plan. Every
//! other statement reads one snapshot of the KV store: a query runs on the
//! row engine, and a write commits one transaction.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use basisdb_columnar::exec::execute as execute_plan;
use basisdb_columnar::plan::Scalar;
use basisdb_mvcc::{OrderedF64, Value};
use sqlparser::ast::Statement;

use crate::catalog::TableSchema;
use crate::kv::{Kv, Snapshot};
use crate::logical::{Command, LType, Logical};
use crate::rows::{self, RowError};
use crate::serve::{Catalog, CatalogError, ServeError};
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

/// Runs `statement`, reading only what it needs. Document tables and row
/// tables may live in different ranges with different leaders, so a node
/// that can read one serves every statement that needs only that one.
///
/// A query first binds against document tables, so a document table shadows
/// a row table of the same name for SELECT while writes still reach the row
/// table. CREATE TABLE refuses a document table's name, but ingest does not
/// yet refuse a row table's name.
pub async fn execute<D: Catalog + Kv>(db: &D, statement: &Statement) -> Result<Output, ServeError> {
    let (documents, pin) = tokio::join!(db.tables(), db.snapshot());

    // A query over a document table needs only the table list.
    if let Ok(names) = &documents {
        let document = |name: &str| names.contains(name).then_some(TableSchema::Documents);
        if let Ok(Command::Query(logical)) = bind(statement, &document) {
            return run_document_query(db, &logical).await;
        }
    }

    // Everything else reads the row tables at one snapshot.
    let pin = pin?;
    let command = bind_at(statement, &*pin, &documents).await?;
    let mut plan = Plan::new(&*pin);
    let output = match command {
        Command::Query(logical) => return run_row_query(&mut plan, &logical).await,
        Command::CreateTable(desc) => {
            // A new row table must not take a document table's name.
            let documents = documents?;
            write::create(&mut plan, &desc, &documents).await?;
            Output::Done { tag: Tag::CreateTable }
        }
        Command::DropTable { name } => {
            write::drop(&mut plan, &name).await?;
            Output::Done { tag: Tag::DropTable }
        }
        Command::Insert { table, rows } => Output::Affected {
            tag: Tag::Insert,
            rows: write::insert(&mut plan, &table, &rows).await?,
        },
        Command::Update { table, sets, filter } => Output::Affected {
            tag: Tag::Update,
            rows: write::update(&mut plan, &table, &sets, filter.as_ref()).await?,
        },
        Command::Delete { table, filter } => Output::Affected {
            tag: Tag::Delete,
            rows: write::delete(&mut plan, &table, filter.as_ref()).await?,
        },
    };
    if let Some(txn) = plan.into_txn()
        && !db.commit(txn).await?
    {
        return Err(RowError::Conflict.into());
    }
    Ok(output)
}

/// Binds `statement` against the row tables `pin` holds, then the document
/// tables. A name that is not a row table needs the document list, so an
/// unreadable list refuses the statement.
async fn bind_at(
    statement: &Statement,
    pin: &dyn Snapshot,
    documents: &Result<BTreeSet<String>, CatalogError>,
) -> Result<Command, ServeError> {
    let mut descriptions: BTreeMap<String, Option<crate::catalog::TableDesc>> = BTreeMap::new();
    // Fetch each descriptor once as binding asks for it.
    loop {
        let (command, missing, failure) = {
            let missing = RefCell::new(None);
            let failure: Cell<Option<ServeError>> = Cell::new(None);
            let lookup = |name: &str| {
                let Some(description) = descriptions.get(name) else {
                    missing.replace(Some(name.to_owned()));
                    return None;
                };
                match (description, documents) {
                    (Some(desc), _) => Some(TableSchema::Rows(desc.clone())),
                    (None, Ok(names)) => names.contains(name).then_some(TableSchema::Documents),
                    (None, Err(error)) => {
                        failure.set(Some(CatalogError::Unavailable(error.to_string()).into()));
                        None
                    }
                }
            };
            (bind(statement, &lookup), missing.into_inner(), failure.take())
        };
        if let Some(name) = missing {
            let description = Plan::new(pin).describe(&name).await?;
            descriptions.insert(name, description);
            continue;
        }
        if let Some(error) = failure {
            return Err(error);
        }
        return Ok(command.map_err(Error::from)?);
    }
}

fn output_columns(logical: &Logical) -> Vec<(String, LType)> {
    logical.columns().iter().map(|(name, e)| (name.clone(), e.ty())).collect()
}

async fn run_row_query(plan: &mut Plan<'_>, logical: &Logical) -> Result<Output, ServeError> {
    let desc = plan.require_table(logical.table()).await?;
    let rows =
        plan.read(&desc, logical.scan_filter()).await?.into_iter().map(|(_, row)| row).collect();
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
