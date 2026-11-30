//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! One connection to Turso or SQLite behind the five calls the workloads
//! make. Each engine runs the way it documents for several writers: Turso
//! in MVCC with `BEGIN CONCURRENT`, SQLite in WAL with `BEGIN IMMEDIATE` and
//! a busy timeout. Both run at `synchronous = FULL`, so a commit returns
//! only after its fsync.

use std::fmt;
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Engine {
    Turso,
    Sqlite,
}

impl Engine {
    pub fn name(self) -> &'static str {
        match self {
            Engine::Turso => "turso",
            Engine::Sqlite => "sqlite",
        }
    }

    fn begin(self) -> &'static str {
        match self {
            Engine::Turso => "BEGIN CONCURRENT",
            Engine::Sqlite => "BEGIN IMMEDIATE",
        }
    }
}

pub enum Param {
    Int(i64),
    Text(String),
}

/// Why a statement failed.
#[derive(Debug)]
pub enum Failure {
    /// The transaction lost to another one: SQLITE_BUSY, a stale snapshot or
    /// a write-write conflict. The application rolls back and starts over.
    Conflict,
    /// Anything else, which ends the run.
    Fatal(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Conflict => f.write_str("conflict"),
            Failure::Fatal(message) => f.write_str(message),
        }
    }
}

pub type Result<T> = std::result::Result<T, Failure>;

/// Long enough that SQLite's writers queue on the lock instead of failing,
/// which is how SQLite documents several writers.
const BUSY_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub enum Database {
    Turso(turso::Database),
    Sqlite(String),
}

impl Database {
    /// Opens the database at path, creating it when it is absent.
    pub fn open(engine: Engine, path: &Path) -> Database {
        let path = path.to_string_lossy().into_owned();
        match engine {
            Engine::Turso => Database::Turso(runtime().block_on(open_turso(&path))),
            Engine::Sqlite => {
                let conn = rusqlite::Connection::open(&path).expect("open SQLite");
                conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;")
                    .expect("set SQLite to WAL");
                Database::Sqlite(path)
            }
        }
    }

    /// A new connection, for the calling thread alone.
    pub fn connect(&self) -> Conn {
        match self {
            Database::Turso(db) => {
                let rt = runtime();
                let conn = db.connect().expect("connect to Turso");
                conn.busy_timeout(BUSY_TIMEOUT).expect("set Turso busy timeout");
                rt.block_on(conn.execute("PRAGMA synchronous = FULL", ()))
                    .expect("set Turso synchronous");
                Conn::Turso { rt, conn }
            }
            Database::Sqlite(path) => {
                let conn = rusqlite::Connection::open(path).expect("open SQLite");
                conn.busy_timeout(BUSY_TIMEOUT).expect("set SQLite busy timeout");
                conn.execute_batch("PRAGMA synchronous = FULL").expect("set SQLite synchronous");
                Conn::Sqlite(conn)
            }
        }
    }
}

/// One single-threaded runtime per connection thread, as Turso's own
/// harness runs it: nothing in a transaction yields on the io_uring backend,
/// so a shared runtime would let one connection starve the others.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a tokio runtime")
}

async fn open_turso(path: &str) -> turso::Database {
    let db = turso::Builder::new_local(path)
        .with_io("io_uring")
        .build()
        .await
        .expect("open Turso");
    let conn = db.connect().expect("connect to Turso");
    conn.pragma_update("journal_mode", "mvcc").await.expect("set Turso to MVCC");
    conn.execute("PRAGMA synchronous = FULL", ()).await.expect("set Turso synchronous");
    db
}

pub enum Conn {
    Turso { rt: tokio::runtime::Runtime, conn: turso::Connection },
    Sqlite(rusqlite::Connection),
}

impl Conn {
    pub fn begin(&mut self, engine: Engine) -> Result<()> {
        self.execute(engine.begin(), Vec::new())
    }

    pub fn commit(&mut self) -> Result<()> {
        self.execute("COMMIT", Vec::new())
    }

    /// Ends a transaction that lost a conflict. Turso may have rolled it back
    /// already, so a refusal here means there was nothing left to undo.
    pub fn rollback(&mut self) {
        let _ = self.execute("ROLLBACK", Vec::new());
    }

    pub fn execute(&mut self, sql: &str, params: Vec<Param>) -> Result<()> {
        match self {
            Conn::Turso { rt, conn } => rt.block_on(async {
                let mut stmt = conn.prepare_cached(sql).await.map_err(turso_failure)?;
                stmt.execute(turso_params(params)).await.map_err(turso_failure)?;
                Ok(())
            }),
            Conn::Sqlite(conn) => {
                let mut stmt = conn.prepare_cached(sql).map_err(sqlite_failure)?;
                stmt.execute(rusqlite::params_from_iter(params.iter()))
                    .map_err(sqlite_failure)?;
                Ok(())
            }
        }
    }

    /// The first column of every row sql returns, as integers.
    pub fn column(&mut self, sql: &str, params: Vec<Param>) -> Result<Vec<i64>> {
        match self {
            Conn::Turso { rt, conn } => rt.block_on(async {
                let mut stmt = conn.prepare_cached(sql).await.map_err(turso_failure)?;
                let mut rows = stmt.query(turso_params(params)).await.map_err(turso_failure)?;
                let mut column = Vec::new();
                while let Some(row) = rows.next().await.map_err(turso_failure)? {
                    match row.get_value(0).map_err(turso_failure)? {
                        turso::Value::Integer(n) => column.push(n),
                        other => return Err(Failure::Fatal(format!("{sql} returned {other:?}"))),
                    }
                }
                Ok(column)
            }),
            Conn::Sqlite(conn) => {
                let mut stmt = conn.prepare_cached(sql).map_err(sqlite_failure)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(params.iter()), |row| row.get(0))
                    .map_err(sqlite_failure)?;
                rows.collect::<rusqlite::Result<Vec<i64>>>().map_err(sqlite_failure)
            }
        }
    }
}

fn turso_params(params: Vec<Param>) -> turso::params::Params {
    let values = params
        .into_iter()
        .map(|param| match param {
            Param::Int(n) => turso::Value::Integer(n),
            Param::Text(s) => turso::Value::Text(s),
        })
        .collect();
    turso::params::Params::Positional(values)
}

/// Turso reports a lost row race as Busy or BusySnapshot, and a commit-time
/// write-write conflict as a plain error naming it.
fn turso_failure(error: turso::Error) -> Failure {
    match error {
        turso::Error::Busy(_) | turso::Error::BusySnapshot(_) => Failure::Conflict,
        turso::Error::Error(message) if message.contains("conflict") => Failure::Conflict,
        other => Failure::Fatal(other.to_string()),
    }
}

fn sqlite_failure(error: rusqlite::Error) -> Failure {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy) => Failure::Conflict,
        _ => Failure::Fatal(error.to_string()),
    }
}

impl rusqlite::ToSql for Param {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        match self {
            Param::Int(n) => n.to_sql(),
            Param::Text(s) => s.to_sql(),
        }
    }
}
