//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! W1: a read-modify-write counter on a few hot keys. Every operation reads
//! one counter and writes it back one higher in a transaction, retrying
//! until it commits, so a lost update would show as a sum below the number
//! of commits.

use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use rand::{rngs::SmallRng, SeedableRng};

use crate::engine::{Conn, Database, Engine, Failure, Param, Result};
use crate::keys::Zipf;
use crate::stats::{self, Clock, Sample, Summary};

#[derive(clap::Args)]
pub struct Args {
    #[arg(long, value_enum)]
    engine: Engine,
    /// Counters to choose from; 1 is the single-hot-key case.
    #[arg(long, default_value_t = 1000)]
    keys: usize,
    /// Zipfian skew of the key choice.
    #[arg(long, default_value_t = 0.99)]
    theta: f64,
    #[arg(long)]
    clients: usize,
    #[arg(long, default_value_t = 30)]
    duration: u64,
    #[arg(long, default_value_t = 3)]
    warmup: u64,
    /// The database file for Turso and SQLite, a connection string for Postgres.
    #[arg(long)]
    db: String,
    /// The CSV this run appends its row to.
    #[arg(long)]
    out: PathBuf,
}

pub fn run(args: &Args) {
    let load_before = stats::loadavg();
    let db = Database::open(args.engine, &args.db);
    populate(&mut db.connect(), args.engine, args.keys);

    let clock = Arc::new(Clock::new(Duration::from_secs(args.warmup), Duration::from_secs(args.duration)));
    let zipf = Arc::new(Zipf::new(args.keys, args.theta));
    let ready = Arc::new(Barrier::new(args.clients));
    let workers: Vec<_> = (0..args.clients)
        .map(|seed| {
            let (db, clock, zipf, ready) = (db.clone(), clock.clone(), zipf.clone(), ready.clone());
            let engine = args.engine;
            thread::spawn(move || {
                let mut conn = db.connect();
                ready.wait();
                work(&mut conn, engine, &clock, &zipf, seed as u64)
            })
        })
        .collect();
    let samples: Vec<Sample> = workers.into_iter().flat_map(|w| w.join().expect("worker")).collect();

    let sum = db.connect().column("SELECT CAST(sum(v) AS INTEGER) FROM counters", Vec::new()).expect("sum")[0];
    let check = if sum == samples.len() as i64 { "ok" } else { "LOST_UPDATES" };
    let measured: Vec<Sample> = samples.iter().copied().filter(|s| clock.measured(s)).collect();
    let summary = Summary::of(&measured, Duration::from_secs(args.duration));
    let dist = if args.keys == 1 { "hot".to_string() } else { format!("zipf{}", args.theta) };
    // An in-process commit never leaves its outcome unknown, so the unknown
    // column, which BasisDB's client can fill, is always 0 here.
    let row = format!(
        "{},1,{dist},{},{},{},0,{},{sum},{check},{load_before},{}",
        args.engine.name(),
        args.clients,
        args.duration,
        summary.csv(),
        samples.len(),
        stats::loadavg()
    );
    let header = format!(
        "system,nodes,dist,clients,duration_s,{},unknown,committed_total,counter_sum,check,load_before,load_after",
        Summary::HEADER
    );
    stats::append_csv(&args.out, &header, &row);
    eprintln!("{row}");
    if check != "ok" {
        std::process::exit(1);
    }
}

/// Creates the counters, every one at zero, in one transaction.
fn populate(conn: &mut Conn, engine: Engine, keys: usize) {
    conn.execute("CREATE TABLE counters (k INTEGER PRIMARY KEY, v INTEGER NOT NULL)", Vec::new())
        .expect("create counters");
    conn.begin(engine).expect("begin");
    for k in 0..keys {
        conn.execute("INSERT INTO counters (k, v) VALUES (?, 0)", vec![Param::Int(k as i64)])
            .expect("insert counter");
    }
    conn.commit().expect("commit counters");
}

fn work(conn: &mut Conn, engine: Engine, clock: &Clock, zipf: &Zipf, seed: u64) -> Vec<Sample> {
    let mut rng = SmallRng::seed_from_u64(seed);
    let mut samples = Vec::new();
    while let Some(started) = clock.next() {
        let key = zipf.draw(&mut rng) as i64;
        let retries = increment(conn, engine, key).unwrap_or_else(|f| panic!("increment: {f}"));
        samples.push(Sample::new(clock, started, retries));
    }
    samples
}

/// Adds one to counter key, starting over after every conflict, and returns
/// how many times it started over.
fn increment(conn: &mut Conn, engine: Engine, key: i64) -> Result<u32> {
    let mut retries = 0;
    loop {
        match attempt(conn, engine, key) {
            Ok(()) => return Ok(retries),
            Err(Failure::Conflict) => {
                conn.rollback();
                retries += 1;
            }
            Err(fatal) => return Err(fatal),
        }
    }
}

fn attempt(conn: &mut Conn, engine: Engine, key: i64) -> Result<()> {
    conn.begin(engine)?;
    let v = conn.column("SELECT v FROM counters WHERE k = ?", vec![Param::Int(key)])?[0];
    conn.execute("UPDATE counters SET v = ? WHERE k = ?", vec![Param::Int(v + 1), Param::Int(key)])?;
    conn.commit()
}
