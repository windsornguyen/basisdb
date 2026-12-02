//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! One statement on a Postgres-protocol server, answered in a form a script
//! reads without a Postgres client of its own.

use tokio_postgres::{NoTls, SimpleQueryMessage};

use crate::engine::Cell;

/// The code a client reports when it cannot connect, so the statement never
/// reached the server.
const UNREACHABLE: &str = "08001";

/// What one statement did. `sqlstate` is absent on success, and also when
/// the connection broke mid-statement, so its outcome is unknown.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Answer {
    pub ok: bool,
    pub rows: Vec<Vec<Cell>>,
    /// Rows a write changed. A query reports none.
    pub affected: Option<u64>,
    pub sqlstate: Option<String>,
    pub message: Option<String>,
}

impl Answer {
    fn failed(sqlstate: Option<&str>, message: String) -> Self {
        Self {
            ok: false,
            rows: Vec::new(),
            affected: None,
            sqlstate: sqlstate.map(str::to_owned),
            message: Some(message),
        }
    }
}

/// Runs `sql` as one simple query on the server at `url`.
pub fn exec(url: &str, sql: &str) -> std::io::Result<Answer> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    Ok(runtime.block_on(run(url, sql)))
}

async fn run(url: &str, sql: &str) -> Answer {
    let client = match tokio_postgres::connect(url, NoTls).await {
        Ok((client, connection)) => {
            tokio::spawn(connection);
            client
        }
        Err(e) => {
            let sqlstate = e.as_db_error().map_or(UNREACHABLE, |db| db.code().code());
            return Answer::failed(Some(sqlstate), describe(&e));
        }
    };
    let messages = match client.simple_query(sql).await {
        Ok(messages) => messages,
        Err(e) => {
            let sqlstate = e.as_db_error().map(|db| db.code().code());
            return Answer::failed(sqlstate, describe(&e));
        }
    };
    let mut rows = Vec::new();
    let mut query = false;
    let mut affected = 0;
    for message in messages {
        match message {
            SimpleQueryMessage::RowDescription(_) => query = true,
            SimpleQueryMessage::Row(row) => {
                rows.push((0..row.len()).map(|i| row.get(i).map(str::to_owned)).collect());
            }
            SimpleQueryMessage::CommandComplete(n) => affected = n,
            _ => {}
        }
    }
    let affected = (!query).then_some(affected);
    Answer { ok: true, rows, affected, sqlstate: None, message: None }
}

/// The server's own message when it sent one, which the client error leaves out.
fn describe(e: &tokio_postgres::Error) -> String {
    e.as_db_error().map_or_else(|| e.to_string(), ToString::to_string)
}
