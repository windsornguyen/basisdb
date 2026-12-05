//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! W2: write skew. Two doctors are on call. Each round resets both to on
//! call, then releases the attempts at once. Each attempt reads both rows
//! and, if both doctors are on call, takes its own doctor off call. A
//! serializable engine lets at most one of them through; snapshot isolation
//! lets both commit, because they write different rows, and leaves nobody
//! on call. A round that ends with nobody on call is an anomaly.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use crate::engine::{Conn, Database, Engine, Failure, Param, Result};
use crate::stats;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long, value_enum)]
    engine: Engine,
    /// Attempts racing in each round; attempt i takes doctor i % 2 + 1 off call.
    #[arg(long, default_value_t = 2)]
    attempts: usize,
    #[arg(long)]
    rounds: u64,
    /// Ends the run early, after this many seconds, if the rounds are not done.
    #[arg(long, default_value_t = 30)]
    max_seconds: u64,
    /// The database file for Turso and SQLite, a connection string for Postgres.
    #[arg(long)]
    db: String,
    #[arg(long)]
    out: PathBuf,
}

/// How a round's attempts went, summed over the run.
#[derive(Default)]
struct Tally {
    conflicts: u64,
    writes: u64,
}

pub fn run(args: &Args) {
    let load_before = stats::loadavg();
    let db = Database::open(args.engine, &args.db);
    let mut coordinator = db.connect();
    coordinator
        .execute("CREATE TABLE doctors (id INTEGER PRIMARY KEY, on_call INTEGER NOT NULL)", Vec::new())
        .expect("create doctors");
    coordinator.execute("INSERT INTO doctors VALUES (1, 1), (2, 1)", Vec::new()).expect("insert doctors");

    // Two barriers per round: one releases the attempts together, one tells
    // the coordinator they are all done.
    let start = Arc::new(Barrier::new(args.attempts + 1));
    let done = Arc::new(Barrier::new(args.attempts + 1));
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..args.attempts)
        .map(|i| {
            let (db, start, done, stop) = (db.clone(), start.clone(), done.clone(), stop.clone());
            let (engine, doctor) = (args.engine, (i % 2 + 1) as i64);
            thread::spawn(move || {
                let mut conn = db.connect();
                let mut tally = Tally::default();
                loop {
                    start.wait();
                    if stop.load(Ordering::Relaxed) {
                        return tally;
                    }
                    let (conflicts, wrote) = leave(&mut conn, engine, doctor).unwrap_or_else(|f| panic!("{f}"));
                    tally.conflicts += u64::from(conflicts);
                    tally.writes += u64::from(wrote);
                    done.wait();
                }
            })
        })
        .collect();

    let began = Instant::now();
    let deadline = Duration::from_secs(args.max_seconds);
    let (mut rounds, mut anomalies) = (0u64, 0u64);
    while rounds < args.rounds && began.elapsed() < deadline {
        reset(&mut coordinator, args.engine);
        start.wait();
        done.wait();
        let on_call = coordinator.column("SELECT CAST(sum(on_call) AS INTEGER) FROM doctors", Vec::new()).expect("sum")[0];
        anomalies += u64::from(on_call == 0);
        rounds += 1;
    }
    let elapsed = began.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    start.wait();
    let tally = workers.into_iter().map(|w| w.join().expect("worker")).fold(Tally::default(), |a, b| Tally {
        conflicts: a.conflicts + b.conflicts,
        writes: a.writes + b.writes,
    });

    let per = |n: f64| anomalies as f64 * n / rounds as f64;
    let row = format!(
        "{},1,{},{rounds},{anomalies},{:.2},{:.1},{},{},{elapsed:.1},{:.1},{load_before},{}",
        args.engine.name(),
        args.attempts,
        per(1e4),
        per(1e6),
        tally.conflicts,
        tally.writes,
        rounds as f64 / elapsed,
        stats::loadavg()
    );
    let header = "system,nodes,attempts,rounds,anomalies,anomalies_per_10k,anomalies_per_1m,conflicts,writes,elapsed_s,rounds_per_s,load_before,load_after";
    stats::append_csv(&args.out, header, &row);
    eprintln!("{row}");
}

/// Puts both doctors back on call.
fn reset(conn: &mut Conn, engine: Engine) {
    loop {
        let reset = conn
            .begin(engine)
            .and_then(|()| conn.execute("UPDATE doctors SET on_call = 1", Vec::new()))
            .and_then(|()| conn.commit());
        match reset {
            Ok(()) => return,
            Err(Failure::Conflict) => conn.rollback(),
            Err(fatal) => panic!("reset: {fatal}"),
        }
    }
}

/// Takes doctor off call if both are on call, starting over after every
/// conflict. Returns the conflicts and whether it wrote.
fn leave(conn: &mut Conn, engine: Engine, doctor: i64) -> Result<(u32, bool)> {
    let mut conflicts = 0;
    loop {
        match attempt(conn, engine, doctor) {
            Ok(wrote) => return Ok((conflicts, wrote)),
            Err(Failure::Conflict) => {
                conn.rollback();
                conflicts += 1;
            }
            Err(fatal) => return Err(fatal),
        }
    }
}

fn attempt(conn: &mut Conn, engine: Engine, doctor: i64) -> Result<bool> {
    conn.begin(engine)?;
    let on_call: i64 = conn.column("SELECT on_call FROM doctors ORDER BY id", Vec::new())?.iter().sum();
    let wrote = on_call == 2;
    if wrote {
        conn.execute("UPDATE doctors SET on_call = 0 WHERE id = ?", vec![Param::Int(doctor)])?;
    }
    conn.commit()?;
    Ok(wrote)
}
