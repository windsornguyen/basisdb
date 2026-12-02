//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The five benchmark queries through parse, bind and lower.
#![allow(clippy::expect_used)]

use basisdb_columnar::jsonbench::jsonbench_plans;
use basisdb_sql::{Error, LowerError, SqlError};

const QUERIES: &str = include_str!("queries.sql");

fn plan(sql: &str) -> Result<basisdb_columnar::plan::Plan, Error> {
    let statements = basisdb_sql::parse(sql)?;
    assert_eq!(statements.len(), 1, "{sql}");
    basisdb_sql::plan(&statements[0])
}

/// The invariant: the benchmark's SQL lowers to exactly the plans the
/// columnar executor is checked against, so its results are this SQL's
/// results. The witness is structural equality of all five plans.
#[test]
fn lowers_to_the_shared_plans() {
    let statements = basisdb_sql::parse(QUERIES).expect("the benchmark queries parse");
    let plans: Vec<_> = statements
        .iter()
        .map(|statement| basisdb_sql::plan(statement).expect("every query lowers"))
        .collect();
    assert_eq!(plans, jsonbench_plans());
}

fn unsupported(construct: &str) -> Error {
    Error::Sql(SqlError::Unsupported { construct: construct.into() })
}

/// The invariant: SQL outside the supported surface is refused with a typed
/// error, never run approximately. Each case is valid or near-valid Postgres
/// that a looser frontend could silently misread.
#[test]
fn refuses_what_it_cannot_run_exactly() {
    let cases = [
        ("SELECT COUNT(*) FROM bluesky JOIN bluesky AS b ON true", unsupported("joins")),
        ("SELECT COUNT(*) OVER () FROM bluesky", unsupported("window functions")),
        (
            "SELECT COUNT(*) FROM bluesky WHERE data ->> 'kind' = 'a' OR data ->> 'kind' = 'b'",
            Error::Lower(LowerError::Expr("($0 ->> 'kind' = 'a' OR $0 ->> 'kind' = 'b')".into())),
        ),
        (
            "SELECT COUNT(*) FROM bluesky WHERE (data ->> 'commit') -> 'collection' = 'x'",
            Error::Sql(SqlError::Operator { operator: "->".into(), operands: "text".into() }),
        ),
        ("SELECT COUNT(*) FROM users", Error::Sql(SqlError::UnknownTable("users".into()))),
        (
            "SELECT COUNT(* FROM bluesky",
            Error::Sql(SqlError::Syntax(
                "sql parser error: Expected: ), found: FROM at Line: 1, Column: 16".into(),
            )),
        ),
        (
            "SELECT data ->> 'did', COUNT(*) FROM bluesky",
            Error::Sql(SqlError::Ungrouped("bluesky.data".into())),
        ),
        (
            "SELECT COUNT(*) FROM (SELECT data FROM bluesky) AS t",
            unsupported("FROM items other than a table"),
        ),
        (
            "SELECT data -> 'commit' AS c, COUNT(*) FROM bluesky GROUP BY c",
            Error::Lower(LowerError::Expr("$0 -> 'commit'".into())),
        ),
        (
            "SELECT MIN(data ->> 'did') FROM bluesky",
            Error::Lower(LowerError::Agg("MIN($0 ->> 'did')".into())),
        ),
    ];
    for (sql, expected) in cases {
        assert_eq!(plan(sql), Err(expected), "{sql}");
    }
}
