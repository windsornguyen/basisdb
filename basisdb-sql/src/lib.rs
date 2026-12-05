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
mod depth;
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
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::Tokenizer;

pub use bind::{Lookup, bind};
pub use depth::MAX_DEPTH;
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

/// Parses `sql`, refusing a statement whose syntax tree could nest deeper
/// than [`MAX_DEPTH`] before the parser builds it.
pub fn parse(sql: &str) -> Result<Vec<Statement>, SqlError> {
    let dialect = PostgreSqlDialect {};
    let syntax = |e: ParserError| SqlError::Syntax(e.to_string());
    let tokens =
        Tokenizer::new(&dialect, sql).tokenize_with_location().map_err(|e| syntax(e.into()))?;
    if depth::depth(&tokens) > MAX_DEPTH {
        return Err(SqlError::TooDeep { limit: MAX_DEPTH });
    }
    Parser::new(&dialect).with_tokens_with_locations(tokens).parse_statements().map_err(syntax)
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
