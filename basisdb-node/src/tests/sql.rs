//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! SQL tables on three nodes, through the session the SQL listener runs.

use anyhow::{Result, bail};
use basisdb_mvcc::Value;
use basisdb_sql::serve::ServeError;
use basisdb_sql::session::{Output, execute};

use super::cluster::Cluster;
use super::versioned::ALL;

/// How often a statement follows leadership before the test gives up.
const MOVES: usize = 20;
/// The code a node that does not lead answers with, before anything is written.
const NOT_SERVING: &str = "57P03";

async fn run_on(cluster: &Cluster, node: usize, sql: &str) -> Result<Result<Output, ServeError>> {
    let statements = basisdb_sql::parse(sql)?;
    let [statement] = statements.as_slice() else { bail!("{sql} is not one statement") };
    Ok(execute(&*cluster.apis[node], statement).await)
}

/// Run `sql` on whichever of `nodes` leads, again while the answer is that it
/// does not, which wrote nothing.
async fn run(cluster: &Cluster, nodes: &[usize], sql: &str) -> Result<Output> {
    for _ in 0..MOVES {
        let leader = cluster.group(nodes).leader().await?;
        match run_on(cluster, leader, sql).await? {
            Err(error) if error.sqlstate() == NOT_SERVING => {}
            result => return Ok(result?),
        }
    }
    bail!("the leader kept moving")
}

fn rows(output: Output) -> Result<Vec<Vec<Value>>> {
    match output {
        Output::Rows { rows, .. } => Ok(rows),
        other => bail!("expected rows, got {other:?}"),
    }
}

/// Invariant: a SQL table committed through one leader reads back the same on
/// the next, and a node that does not lead refuses with `57P03` rather than
/// answer from a stale store. Witness: rows created, inserted and updated on
/// one leader, read after that leader is killed, and a follower's refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_sql_tables_survive_leader_loss() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    run(&cluster, &ALL, "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT, ok BOOLEAN)").await?;
    run(&cluster, &ALL, "INSERT INTO t VALUES (1, 'a', TRUE), (2, 'b', NULL), (3, NULL, FALSE)")
        .await?;
    run(&cluster, &ALL, "UPDATE t SET name = 'z' WHERE id = 2").await?;
    let query = "SELECT id, name, ok FROM t ORDER BY id";
    let before = rows(run(&cluster, &ALL, query).await?)?;
    let expected = vec![
        vec![Value::Int(1), Value::Str("a".into()), Value::Bool(true)],
        vec![Value::Int(2), Value::Str("z".into()), Value::Null],
        vec![Value::Int(3), Value::Null, Value::Bool(false)],
    ];
    assert_eq!(expected, before);

    let leader = cluster.group(&ALL).leader().await?;
    cluster.kill(leader);
    let survivors: Vec<usize> = ALL.into_iter().filter(|node| *node != leader).collect();
    assert_eq!(before, rows(run(&cluster, &survivors, query).await?)?);

    let replacement = cluster.group(&survivors).leader().await?;
    let follower = survivors.iter().copied().find(|node| *node != replacement);
    let Some(follower) = follower else { bail!("no survivor follows") };
    let refused = run_on(&cluster, follower, query).await?;
    let Err(error) = refused else { bail!("a follower answered a SQL query: {refused:?}") };
    assert_eq!(NOT_SERVING, error.sqlstate(), "{error}");
    Ok(())
}
