//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The SQL frontend: Postgres SQL is parsed and bound to the logical IR. A
//! query over an ingested document table lowers to a columnar plan. Every
//! other statement runs over typed tables in the KV store: queries on the row
//! engine, writes as one transaction each.

mod bind;
pub mod catalog;
mod error;
pub mod kv;
pub mod logical;
mod lower;
pub mod rows;
pub mod serve;
pub mod session;
mod write;

use basisdb_columnar::plan::Plan;
use sqlparser::ast::Statement;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

pub use bind::{Lookup, bind};
pub use error::SqlError;
pub use lower::{LowerError, lower};
pub use write::MAX_STATEMENT_ROWS;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Sql(#[from] SqlError),
    #[error(transparent)]
    Lower(#[from] LowerError),
}

impl Error {
    /// The Postgres error code a client sees.
    pub fn sqlstate(&self) -> &'static str {
        match self {
            Self::Sql(e) => e.sqlstate(),
            Self::Lower(_) => "0A000",
        }
    }
}

/// The most SQL text one query string may carry, however many statements it
/// holds, the same as one ingest body.
/// Tokenizing, parsing and binding hold trees hundreds of times the size of
/// the text, so this bound, not the wire protocol's 1 GiB message limit, is
/// what keeps one statement from exhausting the node's memory. No write needs
/// more: its rows must fit one transaction of at most 256 KiB.
pub const MAX_STATEMENT_BYTES: usize = 1 << 20;

pub fn parse(sql: &str) -> Result<Vec<Statement>, SqlError> {
    if sql.len() > MAX_STATEMENT_BYTES {
        return Err(SqlError::StatementTooLarge { bytes: sql.len(), limit: MAX_STATEMENT_BYTES });
    }
    Parser::parse_sql(&PostgreSqlDialect {}, sql).map_err(|e| SqlError::Syntax(e.to_string()))
}

/// The table the benchmark queries in `tests/queries.sql` read.
pub const JSONBENCH_TABLE: &str = "bluesky";

/// Plans `statement` over the one benchmark table.
pub fn plan(statement: &Statement) -> Result<Plan, Error> {
    let lookup =
        |table: &str| (table == JSONBENCH_TABLE).then_some(catalog::TableSchema::Documents);
    match bind(statement, &lookup)? {
        logical::Command::Query(logical) => Ok(lower(&logical)?),
        _ => Err(SqlError::Unsupported { construct: "statements other than SELECT".into() }.into()),
    }
}
