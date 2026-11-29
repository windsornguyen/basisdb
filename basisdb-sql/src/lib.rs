//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The SQL frontend: Postgres SQL is parsed, bound to the logical IR, then
//! lowered to a columnar plan.

mod bind;
mod error;
pub mod logical;
mod lower;
pub mod serve;

use basisdb_columnar::plan::Plan;
use sqlparser::ast::Statement;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

pub use bind::bind;
pub use error::SqlError;
pub use lower::{LowerError, lower};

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

pub fn parse(sql: &str) -> Result<Vec<Statement>, SqlError> {
    Parser::parse_sql(&PostgreSqlDialect {}, sql).map_err(|e| SqlError::Syntax(e.to_string()))
}

/// The table the benchmark queries in `tests/queries.sql` read.
pub const JSONBENCH_TABLE: &str = "bluesky";

/// Plans `statement` over the one benchmark table.
pub fn plan(statement: &Statement) -> Result<Plan, Error> {
    Ok(lower(&bind(statement, &|table| table == JSONBENCH_TABLE)?)?)
}
