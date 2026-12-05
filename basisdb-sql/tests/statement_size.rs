//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The bound on one statement's SQL text.
#![allow(clippy::expect_used)]

use basisdb_sql::{MAX_STATEMENT_BYTES, SqlError};

/// A valid statement of exactly `bytes` bytes. The padding is one comment
/// token, so the test measures the bound and not the parser's cost.
fn statement_of(bytes: usize) -> String {
    let head = "SELECT 1 -- ";
    format!("{head}{}", "x".repeat(bytes - head.len()))
}

/// The invariant: text over the bound is refused before it is tokenized, with
/// SQLSTATE 54000, and text at the bound still parses. Both sides of the
/// boundary pin it to the byte.
#[test]
fn refuses_a_statement_over_the_byte_limit() {
    let at_limit = statement_of(MAX_STATEMENT_BYTES);
    let parsed = basisdb_sql::parse(&at_limit).expect("a statement at the limit parses");
    assert_eq!(parsed.len(), 1);

    let error = basisdb_sql::parse(&statement_of(MAX_STATEMENT_BYTES + 1))
        .expect_err("a statement over the limit is refused");
    assert_eq!(
        error,
        SqlError::StatementTooLarge { bytes: MAX_STATEMENT_BYTES + 1, limit: MAX_STATEMENT_BYTES }
    );
    assert_eq!(error.sqlstate(), "54000");
}
