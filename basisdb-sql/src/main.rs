//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! `bdb-sql`: serve SQL over the Postgres wire protocol.
#![allow(clippy::print_stderr)]

use std::collections::BTreeSet;
use std::future::{self, Future};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use basisdb_columnar::segment::Segment;
use basisdb_columnar::store::read_table;
use basisdb_mvcc::{SharedPin, Txn};
use basisdb_sql::JSONBENCH_TABLE;
use basisdb_sql::kv::{Kv, KvError, Memory};
use basisdb_sql::serve::{Catalog, CatalogError, Login, serve};
use clap::{Parser, Subcommand};
use miette::{IntoDiagnostic, Result};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

#[derive(Parser)]
#[command(name = "bdb-sql", about = "Serve SQL over the Postgres wire protocol")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Answer simple queries from psql or any Postgres client.
    Serve {
        /// A directory of columnar segments.
        #[arg(long)]
        data: PathBuf,
        /// A loopback address, because every connection is trusted.
        #[arg(long, default_value = "127.0.0.1:5433")]
        listen: SocketAddr,
    },
}

/// One directory of segments, served as the benchmark table, beside SQL
/// tables kept in memory.
struct Directory {
    segments: Vec<Segment>,
    tables: Memory,
}

impl Kv for Directory {
    fn snapshot(&self) -> impl Future<Output = Result<SharedPin, KvError>> + Send {
        self.tables.snapshot()
    }

    fn commit(&self, txn: Txn) -> impl Future<Output = Result<bool, KvError>> + Send {
        self.tables.commit(txn)
    }
}

impl Catalog for Directory {
    fn tables(&self) -> impl Future<Output = Result<BTreeSet<String>, CatalogError>> + Send {
        future::ready(Ok(BTreeSet::from([JSONBENCH_TABLE.to_owned()])))
    }

    fn scan(
        &self,
        _table: &str,
    ) -> impl Future<Output = Result<Vec<Segment>, CatalogError>> + Send {
        future::ready(Ok(self.segments.clone()))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let Command::Serve { data, listen } = Cli::parse().command;
    if !listen.ip().is_loopback() {
        return Err(miette::miette!(
            "bdb-sql trusts every connection, so --listen must be a loopback address"
        ));
    }
    let segments = read_table(&data, None).into_diagnostic()?;
    let listener = TcpListener::bind(listen).await.into_diagnostic()?;
    eprintln!("bdb-sql listening on {listen}");
    // The segments are read before serving, so only the open-file limit bounds connections.
    let slots = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
    let db = Arc::new(Directory { segments, tables: Memory::new() });
    serve(listener, slots, db, Login::Trust).await.into_diagnostic()
}
