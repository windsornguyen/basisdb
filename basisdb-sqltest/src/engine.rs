//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The engines a statement runs on, each reduced to one comparable outcome:
//! BasisDB in process, SQLite in process, and any server that speaks the
//! Postgres protocol, BasisDB and Postgres alike.

use basisdb_mvcc::Value;
use basisdb_sql::SqlError;
use basisdb_sql::kv::Memory;
use basisdb_sql::serve::ServeError;
use basisdb_sql::session::{self, Output};
use rusqlite::types::ValueRef;
use tokio::runtime::Runtime;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

use crate::generate::{Kind, Stmt, Ty};

/// A cell as text, the way the Postgres protocol sends it.
pub type Cell = Option<String>;

/// What one statement did, in terms every engine shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Rows(Vec<Vec<Cell>>),
    Affected(u64),
    Done,
    Failed(Class),
    /// The engine could not say what happened: the node lost leadership,
    /// the commit's outcome is unknown, or a concurrent write won.
    Ambiguous(String),
}

/// An error class every engine reports the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Class {
    /// A primary key or NOT NULL constraint refused the statement.
    Integrity,
    UndefinedTable,
    DuplicateTable,
    Other(String),
}

pub trait Engine {
    fn run(&mut self, stmt: &Stmt) -> Outcome;
}

fn classify(sqlstate: &str, message: &str) -> Class {
    match sqlstate {
        "23505" | "23502" => Class::Integrity,
        "42P01" => Class::UndefinedTable,
        "42P07" => Class::DuplicateTable,
        code => Class::Other(format!("{code}: {message}")),
    }
}

/// Codes after which the statement may or may not have run.
fn is_ambiguous(sqlstate: &str) -> bool {
    matches!(sqlstate, "57P03" | "40001" | "40003")
}

/// BasisDB's session over an in-process store.
pub struct InProcess {
    db: Memory,
    runtime: Runtime,
}

impl InProcess {
    pub fn new() -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        Ok(Self { db: Memory::new(), runtime })
    }

    /// Runs one statement of Postgres SQL on the session.
    pub fn execute(&self, sql: &str) -> Result<Output, StatementError> {
        let statements = basisdb_sql::parse(sql)?;
        let [statement] = statements.as_slice() else {
            return Err(StatementError::NotOne(statements.len()));
        };
        Ok(self.runtime.block_on(session::execute(&self.db, statement))?)
    }
}

/// A statement the in-process session did not run.
#[derive(Debug, thiserror::Error)]
pub enum StatementError {
    #[error(transparent)]
    Parse(#[from] SqlError),
    #[error("The text holds {0} statements, and a call runs exactly one.")]
    NotOne(usize),
    #[error(transparent)]
    Execute(#[from] ServeError),
}

impl StatementError {
    /// The Postgres error code a client sees.
    pub fn sqlstate(&self) -> &'static str {
        match self {
            Self::Parse(e) => e.sqlstate(),
            Self::NotOne(_) => "0A000",
            Self::Execute(e) => e.sqlstate(),
        }
    }
}

impl Engine for InProcess {
    fn run(&mut self, stmt: &Stmt) -> Outcome {
        match self.execute(&stmt.postgres) {
            Ok(Output::Rows { rows, .. }) => {
                Outcome::Rows(rows.iter().map(|row| row.iter().map(to_text).collect()).collect())
            }
            Ok(Output::Affected { rows, .. }) => Outcome::Affected(rows),
            Ok(Output::Done { .. }) => Outcome::Done,
            Err(e) if is_ambiguous(e.sqlstate()) => Outcome::Ambiguous(e.to_string()),
            Err(e) => Outcome::Failed(classify(e.sqlstate(), &e.to_string())),
        }
    }
}

/// A value as the Postgres protocol's text format writes it.
fn to_text(value: &Value) -> Cell {
    match value {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { "t" } else { "f" }.into()),
        Value::Int(n) => Some(n.to_string()),
        Value::Str(s) => Some(s.clone()),
        other => Some(format!("{other:?}")),
    }
}

/// SQLite in memory, the oracle that needs nothing installed.
pub struct Sqlite {
    conn: rusqlite::Connection,
}

impl Sqlite {
    pub fn new() -> rusqlite::Result<Self> {
        Ok(Self { conn: rusqlite::Connection::open_in_memory()? })
    }

    fn query(&self, sql: &str, types: &[Ty]) -> rusqlite::Result<Vec<Vec<Cell>>> {
        let mut statement = self.conn.prepare(sql)?;
        let mut rows = statement.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let cells = types
                .iter()
                .enumerate()
                .map(|(i, ty)| row.get_ref(i).map(|cell| sqlite_to_text(cell, *ty)))
                .collect::<rusqlite::Result<_>>()?;
            out.push(cells);
        }
        Ok(out)
    }
}

/// SQLite stores booleans as integers, so the expected type decides.
fn sqlite_to_text(cell: ValueRef<'_>, ty: Ty) -> Cell {
    match (cell, ty) {
        (ValueRef::Null, _) => None,
        (ValueRef::Integer(n), Ty::Bool) => Some(if n != 0 { "t" } else { "f" }.into()),
        (ValueRef::Integer(n), _) => Some(n.to_string()),
        (ValueRef::Text(bytes), _) => Some(String::from_utf8_lossy(bytes).into_owned()),
        (ValueRef::Real(x), _) => Some(x.to_string()),
        (ValueRef::Blob(_), _) => Some("<blob>".into()),
    }
}

impl Engine for Sqlite {
    fn run(&mut self, stmt: &Stmt) -> Outcome {
        let result = match &stmt.kind {
            Kind::Query { types, .. } => self.query(&stmt.sqlite, types).map(Outcome::Rows),
            Kind::Write => self.conn.execute(&stmt.sqlite, []).map(|n| Outcome::Affected(n as u64)),
            Kind::Create(_) | Kind::Drop(_) => {
                self.conn.execute(&stmt.sqlite, []).map(|_| Outcome::Done)
            }
        };
        result.unwrap_or_else(|e| Outcome::Failed(classify_sqlite(&e)))
    }
}

fn classify_sqlite(e: &rusqlite::Error) -> Class {
    let message = e.to_string();
    match e {
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::ConstraintViolation
                && (message.contains("UNIQUE") || message.contains("NOT NULL")) =>
        {
            Class::Integrity
        }
        _ if message.contains("no such table") => Class::UndefinedTable,
        _ if message.contains("already exists") => Class::DuplicateTable,
        _ => Class::Other(message),
    }
}

/// A server that speaks the Postgres protocol, over the simple-query flow.
pub struct Pg {
    client: Client,
    runtime: Runtime,
}

/// A Postgres-protocol server that cannot be reached.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("The client runtime did not start: {0}")]
    Runtime(#[from] std::io::Error),
    #[error("Connecting failed: {0}")]
    Connect(#[from] tokio_postgres::Error),
}

impl Pg {
    pub fn connect(url: &str) -> Result<Self, ConnectError> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let client = runtime.block_on(async {
            let (client, connection) = tokio_postgres::connect(url, NoTls).await?;
            tokio::spawn(connection);
            Ok::<_, tokio_postgres::Error>(client)
        })?;
        Ok(Self { client, runtime })
    }
}

impl Engine for Pg {
    fn run(&mut self, stmt: &Stmt) -> Outcome {
        let messages = match self.runtime.block_on(self.client.simple_query(&stmt.postgres)) {
            Ok(messages) => messages,
            Err(e) => {
                return match e.as_db_error() {
                    Some(db) if is_ambiguous(db.code().code()) => {
                        Outcome::Ambiguous(db.message().into())
                    }
                    Some(db) => Outcome::Failed(classify(db.code().code(), db.message())),
                    None => Outcome::Ambiguous(e.to_string()),
                };
            }
        };
        let mut rows = Vec::new();
        let mut affected = 0;
        for message in messages {
            match message {
                SimpleQueryMessage::Row(row) => {
                    rows.push((0..row.len()).map(|i| row.get(i).map(str::to_owned)).collect());
                }
                SimpleQueryMessage::CommandComplete(n) => affected = n,
                _ => {}
            }
        }
        match stmt.kind {
            Kind::Query { .. } => Outcome::Rows(rows),
            Kind::Write => Outcome::Affected(affected),
            Kind::Create(_) | Kind::Drop(_) => Outcome::Done,
        }
    }
}

/// Whether two outcomes agree. Rows of an unordered query compare as
/// multisets.
pub fn agree(a: &Outcome, b: &Outcome, ordered: bool) -> bool {
    match (a, b) {
        (Outcome::Rows(x), Outcome::Rows(y)) if !ordered => {
            let (mut x, mut y) = (x.clone(), y.clone());
            x.sort();
            y.sort();
            x == y
        }
        (a, b) => a == b,
    }
}
