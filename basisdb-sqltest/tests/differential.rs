//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! BasisDB's SQL against SQLite, statement by statement.
#![allow(clippy::expect_used, clippy::panic)]

use basisdb_sqltest::engine::{InProcess, Sqlite};
use basisdb_sqltest::generate::Source;
use basisdb_sqltest::{Verdict, check};
use hegel::TestCase;
use hegel::generators as gs;

/// The property test's draws as the generator's choices, so a failure
/// shrinks to the shortest statement stream that shows it.
struct Draws<'a>(&'a TestCase);

impl Source for Draws<'_> {
    fn below(&mut self, n: usize) -> usize {
        self.0.draw(gs::integers::<usize>().min_value(0).max_value(n - 1))
    }
}

const STEPS: usize = 60;

/// Invariant: every statement the generator writes gives the same rows,
/// row counts and error class on BasisDB as on SQLite.
/// Witness: 60 statements per case over up to three tables, mixing DDL,
/// inserts that collide on keys and NOT NULL columns, updates and deletes
/// with and without a pinned primary key, and grouped and ordered queries.
#[hegel::test]
fn sql_matches_sqlite(tc: TestCase) {
    let mut basisdb = InProcess::new().expect("a runtime starts");
    let mut sqlite = Sqlite::new().expect("SQLite opens in memory");
    match check(&mut basisdb, &mut sqlite, &mut Draws(&tc), "t", STEPS) {
        Verdict::Agree { .. } => {}
        verdict => panic!("{verdict:#?}"),
    }
}
