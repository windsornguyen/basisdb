//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! `bdb-sql`: serve SQL over the Postgres wire protocol.
#![allow(clippy::print_stderr)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use basisdb_columnar::store::read_table;
use basisdb_sql::serve::Handler;
use clap::{Parser, Subcommand};
use miette::{IntoDiagnostic, Result};
use tokio::net::TcpListener;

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
        #[arg(long, default_value = "127.0.0.1:5433")]
        listen: SocketAddr,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let Command::Serve { data, listen } = Cli::parse().command;
    let segments = read_table(&data, None).into_diagnostic()?;
    let handler = Arc::new(Handler::new(segments));
    let listener = TcpListener::bind(listen).await.into_diagnostic()?;
    eprintln!("bdb-sql listening on {listen}");
    loop {
        let (socket, peer) = listener.accept().await.into_diagnostic()?;
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            if let Err(e) = pgwire::tokio::process_socket(socket, None, handler).await {
                eprintln!("connection from {peer} failed: {e}");
            }
        });
    }
}
