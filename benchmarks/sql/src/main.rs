//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The SQL side of the BasisDB comparison in benchmarks/: Turso and SQLite
//! in process, Postgres over its Unix socket, one OS thread per connection.
//! W3 runs Turso's own perf/throughput harness for Turso and SQLite; this
//! binary runs every other workload, and W3 for Postgres.

mod counter;
mod engine;
mod insert;
mod keys;
mod skew;
mod stats;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "sqlbench")]
struct Cli {
    #[command(subcommand)]
    workload: Workload,
}

#[derive(Subcommand)]
enum Workload {
    /// W1: hot-key read-modify-write counter.
    Counter(counter::Args),
    /// W2: write skew between two doctors on call.
    Skew(skew::Args),
    /// W3-style inserts: W3 for Postgres, the soak (W4) and the kill test (W5).
    Insert(insert::Args),
    /// Prints the SQLite version rusqlite bundles.
    Versions,
}

fn main() {
    match Cli::parse().workload {
        Workload::Counter(args) => counter::run(&args),
        Workload::Skew(args) => skew::run(&args),
        Workload::Insert(args) => insert::run(&args),
        Workload::Versions => println!("sqlite {}", rusqlite::version()),
    }
}
