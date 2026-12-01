//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! `bdb-sqlcheck`: runs generated SQL on BasisDB and an oracle and reports
//! the first statement where they disagree.
#![allow(clippy::print_stdout, clippy::exit)]

use basisdb_sqltest::engine::{Engine, InProcess, Pg, Sqlite};
use basisdb_sqltest::exec::exec;
use basisdb_sqltest::{Verdict, check};
use clap::{Parser, Subcommand};
use miette::{IntoDiagnostic, Result};
use rand::SeedableRng;
use rand::rngs::StdRng;

#[derive(Parser)]
#[command(name = "bdb-sqlcheck", about = "Check BasisDB's SQL against SQLite or Postgres")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one seeded statement stream on a target and an oracle.
    ///
    /// Exits 0 when they agree, 1 when they differ, and 2 when an engine
    /// could not say what a statement did.
    Diff {
        /// `in-process`, or a `postgres://` URL of a BasisDB node.
        #[arg(long, default_value = "in-process")]
        target: String,
        /// `sqlite`, or a `postgres://` URL of a Postgres server.
        #[arg(long, default_value = "sqlite")]
        oracle: String,
        #[arg(long)]
        seed: u64,
        #[arg(long, default_value_t = 60)]
        steps: usize,
        /// Tables are named from this prefix, so runs can share a database.
        #[arg(long, default_value = "t")]
        prefix: String,
    },
    /// Run one statement on a `postgres://` URL and print what it did as
    /// one JSON line. Exits 0 when it succeeded and 1 when it did not.
    Exec {
        #[arg(long)]
        target: String,
        sql: String,
    },
}

fn engine(spec: &str) -> Result<Box<dyn Engine>> {
    Ok(match spec {
        "in-process" => Box::new(InProcess::new().into_diagnostic()?),
        "sqlite" => Box::new(Sqlite::new().into_diagnostic()?),
        url => Box::new(Pg::connect(url).into_diagnostic()?),
    })
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Diff { target, oracle, seed, steps, prefix } => {
            diff(&target, &oracle, seed, steps, &prefix)
        }
        Command::Exec { target, sql } => {
            let answer = exec(&target, &sql).into_diagnostic()?;
            println!("{}", serde_json::to_string(&answer).into_diagnostic()?);
            std::process::exit(i32::from(!answer.ok))
        }
    }
}

fn diff(target: &str, oracle: &str, seed: u64, steps: usize, prefix: &str) -> Result<()> {
    // An engine that cannot connect ran nothing, so the run says nothing either way.
    let (mut target, mut oracle) = match (engine(target), engine(oracle)) {
        (Ok(target), Ok(oracle)) => (target, oracle),
        (Err(e), _) | (_, Err(e)) => {
            let verdict = Verdict::Inconclusive { steps: 0, reason: e.to_string() };
            return report(seed, &verdict);
        }
    };
    let verdict =
        check(&mut *target, &mut *oracle, &mut StdRng::seed_from_u64(seed), prefix, steps);
    report(seed, &verdict)
}

fn report(seed: u64, verdict: &Verdict) -> Result<()> {
    let (code, report) = match verdict {
        Verdict::Agree { steps, tally } => {
            (0, serde_json::json!({ "seed": seed, "steps": steps, "tally": tally }))
        }
        Verdict::Differ { steps, mismatch } => (
            1,
            serde_json::json!({
                "seed": seed,
                "steps": steps,
                "statement": mismatch.statement,
                "target": format!("{:?}", mismatch.target),
                "oracle": format!("{:?}", mismatch.oracle),
            }),
        ),
        Verdict::Inconclusive { steps, reason } => {
            (2, serde_json::json!({ "seed": seed, "steps": steps, "inconclusive": reason }))
        }
    };
    println!("{report}");
    std::process::exit(code)
}
