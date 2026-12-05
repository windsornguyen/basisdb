//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Statements that nest deeper than the bound, refused before they parse.
#![allow(clippy::expect_used)]

use basisdb_sql::{Error, MAX_DEPTH, SqlError};

/// Parses and plans `sql` on a 2 MiB stack, a tokio worker's, where the
/// server runs statements. A stack overflow there aborts the process.
fn plan_on_worker_stack(sql: String) -> Result<(), Error> {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let statements = basisdb_sql::parse(&sql)?;
            statements.iter().try_for_each(|statement| basisdb_sql::plan(statement).map(drop))
        })
        .expect("the thread starts")
        .join()
        .expect("planning does not panic")
}

fn sum(terms: usize) -> String {
    vec!["1"; terms].join(" + ")
}

fn too_deep() -> Result<(), Error> {
    Err(Error::Sql(SqlError::TooDeep { limit: MAX_DEPTH }))
}

/// The invariant: a statement whose syntax tree could nest past
/// `MAX_DEPTH` is refused with a typed error before the tree is built, so
/// no pass over the tree overflows a worker stack. The witnesses are chains
/// the parser builds in a loop: one deep enough to overflow binding, one
/// deep enough to overflow dropping the tree after a syntax error, and a
/// chain of set operations whose links hide behind commas.
#[test]
fn refuses_chains_past_the_bound() {
    let cases = [
        format!("SELECT {} FROM bluesky", sum(5_000)),
        format!("SELECT {} FROM", sum(50_000)),
        vec!["SELECT 1, 1"; 50_000].join(" UNION "),
    ];
    for sql in cases {
        let head: String = sql.chars().take(40).collect();
        assert_eq!(plan_on_worker_stack(sql), too_deep(), "{head}");
    }
}

/// The invariant: the bound counts tokens exactly, so a chain of
/// `MAX_DEPTH` tokens binds on a worker stack and one more token is
/// refused. `SELECT`, `FROM` and the table name are three of the tokens.
/// The columnar plan cannot add constants, so a chain that binds is
/// refused only when it lowers.
#[test]
fn binds_a_chain_at_the_bound() {
    let terms = (MAX_DEPTH - 2) / 2;
    let at_bound = plan_on_worker_stack(format!("SELECT {} FROM bluesky", sum(terms)));
    assert!(matches!(at_bound, Err(Error::Lower(_))), "{at_bound:?}");
    assert_eq!(plan_on_worker_stack(format!("SELECT {} + 1 FROM bluesky", sum(terms))), too_deep());
}
