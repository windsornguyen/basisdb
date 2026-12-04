//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Concurrent SQL transfers keep the bank's total.
#![allow(clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use basisdb_mvcc::Value;
use basisdb_sql::kv::Memory;
use basisdb_sql::session::{Output, execute};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

const ACCOUNTS: i64 = 10;
const BALANCE: i64 = 100;
const WRITERS: u64 = 8;
const TRANSFERS: usize = 200;

async fn run(db: &Memory, sql: &str) -> Result<Output, String> {
    let statements = basisdb_sql::parse(sql).expect("the statement parses");
    execute(db, &statements[0]).await.map_err(|e| e.sqlstate().to_owned())
}

/// Invariant: transfers are atomic and serializable, so every audit sees the
/// starting total and every account, and every refusal is a retryable
/// conflict.
/// Witness: 8 writers make 1,600 transfers between 10 accounts while a
/// reader audits. Commits yield first, so statements interleave between
/// their snapshot and their commit, and at least one conflict must occur.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transfers_keep_the_total() {
    let db = Arc::new(Memory::racing());
    run(&db, "CREATE TABLE bank (id BIGINT PRIMARY KEY, balance BIGINT NOT NULL)")
        .await
        .expect("create");
    let rows: Vec<String> = (0..ACCOUNTS).map(|id| format!("({id}, {BALANCE})")).collect();
    run(&db, &format!("INSERT INTO bank VALUES {}", rows.join(", "))).await.expect("insert");

    let conflicts = Arc::new(AtomicUsize::new(0));
    let mut writers = Vec::new();
    for seed in 0..WRITERS {
        let (db, conflicts) = (Arc::clone(&db), Arc::clone(&conflicts));
        writers.push(tokio::spawn(async move {
            let mut rng = StdRng::seed_from_u64(seed);
            for _ in 0..TRANSFERS {
                let (a, b, k) = (
                    rng.random_range(0..ACCOUNTS),
                    rng.random_range(0..ACCOUNTS),
                    rng.random_range(1..5),
                );
                if a == b {
                    continue;
                }
                let sql = format!(
                    "UPDATE bank SET balance = balance + CASE WHEN id = {b} THEN {k} ELSE -{k} END \
                     WHERE id IN ({a}, {b})"
                );
                loop {
                    match run(&db, &sql).await {
                        Ok(_) => break,
                        Err(code) if code == "40001" => {
                            conflicts.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(code) => panic!("a transfer failed with {code}"),
                    }
                }
            }
        }));
    }
    let audits = {
        let db = Arc::clone(&db);
        tokio::spawn(async move {
            let mut audits = 0;
            loop {
                let Ok(Output::Rows { rows, .. }) =
                    run(&db, "SELECT sum(balance), count(*) FROM bank").await
                else {
                    panic!("an audit failed");
                };
                assert_eq!(rows, vec![vec![Value::Int(ACCOUNTS * BALANCE), Value::Int(ACCOUNTS)]]);
                audits += 1;
                if audits >= 500 {
                    return audits;
                }
                tokio::task::yield_now().await;
            }
        })
    };
    for writer in writers {
        writer.await.expect("a writer finishes");
    }
    assert!(audits.await.expect("the auditor finishes") > 0);
    assert!(
        conflicts.load(Ordering::Relaxed) > 0,
        "no transfer ever conflicted, so OCC went untested"
    );
}
