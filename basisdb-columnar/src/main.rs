//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! `bdb-columnar`: run columnar plans over JSON documents.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use flate2::read::MultiGzDecoder;
use miette::{IntoDiagnostic, Result, WrapErr};

use basisdb_columnar::exec;
use basisdb_columnar::jsonbench::jsonbench_plans;
use basisdb_columnar::reference;
use basisdb_columnar::segment::InvalidLines;
use basisdb_columnar::store;

#[derive(Parser)]
#[command(name = "bdb-columnar", about = "Run columnar plans over JSON documents")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Shred gzipped NDJSON files into a new table of segment files.
    Load {
        /// The table directory to create.
        dir: PathBuf,
        /// Gzipped NDJSON files.
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Leave out lines that are not JSON objects instead of failing.
        #[arg(long)]
        skip_invalid: bool,
    },
    /// Run `JSONBench` queries over a table, reading only the paths each reads.
    Query {
        /// The table directory.
        dir: PathBuf,
        /// The queries to run.
        #[arg(required = true)]
        queries: Vec<Query>,
    },
    /// Run `JSONBench` queries with the reference interpreter over gzipped NDJSON.
    Reference {
        /// A gzipped NDJSON file.
        input: PathBuf,
        /// Read at most this many lines.
        #[arg(long)]
        lines: Option<usize>,
        /// The queries to run.
        #[arg(required = true)]
        queries: Vec<Query>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Query {
    Q1,
    Q2,
    Q3,
    Q4,
    Q5,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Load { dir, inputs, skip_invalid } => run_load(&dir, &inputs, skip_invalid),
        Command::Query { dir, queries } => run_query(&dir, &queries),
        Command::Reference { input, lines, queries } => run_reference(&input, lines, &queries),
    }
}

fn run_load(dir: &Path, inputs: &[PathBuf], skip_invalid: bool) -> Result<()> {
    let invalid = if skip_invalid { InvalidLines::Skip } else { InvalidLines::Reject };
    let report = store::load(dir, inputs, invalid).into_diagnostic()?;
    writeln!(
        std::io::stdout().lock(),
        "rows {}\nskipped_lines {}\nsegments {}\ncolumns {}\nbytes {}",
        report.rows,
        report.skipped_lines,
        report.segments,
        report.columns,
        report.bytes
    )
    .into_diagnostic()
}

fn run_query(dir: &Path, queries: &[Query]) -> Result<()> {
    let plans = jsonbench_plans();
    let mut stdout = std::io::stdout().lock();
    for &query in queries {
        let plan = &plans[query as usize];
        let segments = store::read_table(dir, plan.paths().as_deref()).into_diagnostic()?;
        let table = exec::execute(plan, &segments).into_diagnostic()?;
        writeln!(stdout, "-- q{}", query as usize + 1).into_diagnostic()?;
        table.write_tsv(&mut stdout).into_diagnostic()?;
    }
    Ok(())
}

fn run_reference(input: &Path, limit: Option<usize>, queries: &[Query]) -> Result<()> {
    let file = fs_err::File::open(input).into_diagnostic()?;
    let lines: Vec<String> = BufReader::new(MultiGzDecoder::new(file))
        .lines()
        .take(limit.unwrap_or(usize::MAX))
        .collect::<Result<_, _>>()
        .into_diagnostic()
        .wrap_err_with(|| format!("reading {}", input.display()))?;
    let plans = jsonbench_plans();
    let mut stdout = std::io::stdout().lock();
    for &query in queries {
        let table = reference::execute(&plans[query as usize], &lines).into_diagnostic()?;
        writeln!(stdout, "-- q{}", query as usize + 1).into_diagnostic()?;
        table.write_tsv(&mut stdout).into_diagnostic()?;
    }
    Ok(())
}
