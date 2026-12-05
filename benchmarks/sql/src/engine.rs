//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! One connection to Turso, SQLite or Postgres behind the five calls the
//! workloads make. Each engine runs the way it documents for several
//! writers:
//!
//! - Turso in MVCC with `BEGIN CONCURRENT`, and in its default WAL mode
//!   with `BEGIN IMMEDIATE`.
//! - SQLite in WAL with `BEGIN IMMEDIATE` and a busy timeout.
//! - Postgres at `SERIALIZABLE`, retrying serialization failures as its
//!   documentation tells applications at that level to.
//!
//! Turso and SQLite run at `synchronous = FULL`, and the Postgres server at
//! `synchronous_commit = on`, so every commit returns after its fsync.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Engine {
    Turso,
    TursoWal,
    Sqlite,
    Postgres,
}

impl Engine {
    pub fn name(self) -> &'static str {
        match self {
            Engine::Turso => "turso",
            Engine::TursoWal => "turso-wal",
            Engine::Sqlite => "sqlite",
            Engine::Postgres => "postgres",
        }
    }

    fn begin(self) -> &'static str {
        match self {
            Engine::Turso => "BEGIN CONCURRENT",
            Engine::TursoWal | Engine::Sqlite => "BEGIN IMMEDIATE",
            Engine::Postgres => "BEGIN ISOLATION LEVEL SERIALIZABLE",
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
    /// The transaction lost to another one: SQLITE_BUSY, a stale snapshot,
    /// a write-write conflict, or a Postgres serialization failure or
    /// deadlock. The application rolls back and starts over.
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
    Postgres(String),
}

impl Database {
    /// Opens the database: a file path for Turso and SQLite, created when
    /// absent, or a connection string for Postgres.
    pub fn open(engine: Engine, db: &str) -> Database {
        match engine {
            Engine::Turso | Engine::TursoWal => Database::Turso(runtime().block_on(open_turso(engine, db))),
            Engine::Sqlite => {
                let conn = rusqlite::Connection::open(db).expect("open SQLite");
                conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;")
                    .expect("set SQLite to WAL");
                Database::Sqlite(db.to_string())
            }
            Engine::Postgres => Database::Postgres(db.to_string()),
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
            Database::Postgres(conninfo) => Conn::Postgres {
                client: postgres::Client::connect(conninfo, postgres::NoTls).expect("connect to Postgres"),
                statements: HashMap::new(),
            },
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

/// Opens Turso with io_uring, in MVCC for `turso` and in its default WAL
/// journal for `turso-wal`.
async fn open_turso(engine: Engine, path: &str) -> turso::Database {
    let db = turso::Builder::new_local(path)
        .with_io("io_uring")
        .build()
        .await
        .expect("open Turso");
    let conn = db.connect().expect("connect to Turso");
    if engine == Engine::Turso {
        conn.pragma_update("journal_mode", "mvcc").await.expect("set Turso to MVCC");
    }
    conn.execute("PRAGMA synchronous = FULL", ()).await.expect("set Turso synchronous");
    db
}

pub enum Conn {
    Turso { rt: tokio::runtime::Runtime, conn: turso::Connection },
    Sqlite(rusqlite::Connection),
    Postgres {
        client: postgres::Client,
        /// Prepared once per connection, as Turso and SQLite cache theirs.
        statements: HashMap<String, postgres::Statement>,
    },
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
            Conn::Postgres { client, statements } => {
                let stmt = prepare(client, statements, sql)?;
                client.execute(&stmt, &postgres_params(&params)).map_err(postgres_failure)?;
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
            Conn::Postgres { client, statements } => {
                let stmt = prepare(client, statements, sql)?;
                let rows = client.query(&stmt, &postgres_params(&params)).map_err(postgres_failure)?;
                rows.iter().map(|row| row.try_get::<_, i64>(0).map_err(postgres_failure)).collect()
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

/// Prepares sql on the first use and reuses the statement after.
fn prepare(
    client: &mut postgres::Client,
    statements: &mut HashMap<String, postgres::Statement>,
    sql: &str,
) -> Result<postgres::Statement> {
    if let Some(stmt) = statements.get(sql) {
        return Ok(stmt.clone());
    }
    let stmt = client.prepare(&postgres_sql(sql)).map_err(postgres_failure)?;
    statements.insert(sql.to_string(), stmt.clone());
    Ok(stmt)
}

/// Rewrites the workloads' SQLite dialect for Postgres: `?` placeholders
/// become `$1`, `$2`, ..., and INTEGER becomes BIGINT, the 64-bit integer
/// SQLite's INTEGER is. The workloads' SQL has neither inside a literal.
fn postgres_sql(sql: &str) -> String {
    let sql = sql.replace("INTEGER", "BIGINT");
    let mut out = String::with_capacity(sql.len() + 8);
    let mut n = 0;
    for c in sql.chars() {
        if c == '?' {
            n += 1;
            out.push_str(&format!("${n}"));
        } else {
            out.push(c);
        }
    }
    out
}

fn postgres_params(params: &[Param]) -> Vec<&(dyn postgres::types::ToSql + Sync)> {
    params
        .iter()
        .map(|param| match param {
            Param::Int(n) => n as &(dyn postgres::types::ToSql + Sync),
            Param::Text(s) => s as &(dyn postgres::types::ToSql + Sync),
        })
        .collect()
}

fn postgres_failure(error: postgres::Error) -> Failure {
    match error.code() {
        Some(&postgres::error::SqlState::T_R_SERIALIZATION_FAILURE)
        | Some(&postgres::error::SqlState::T_R_DEADLOCK_DETECTED) => Failure::Conflict,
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
