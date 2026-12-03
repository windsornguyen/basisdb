//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! SQL tables on three nodes, through the session the SQL listener runs.

use std::collections::BTreeSet;
use std::ops::Bound;
use std::sync::Arc;

use anyhow::{Result, bail};
use basisdb_columnar::segment::Segment;
use basisdb_mvcc::{Compare, CompareResult, Op, Target, Txn, Value};
use basisdb_sql::kv::{Kv, KvError, keys};
use basisdb_sql::serve::{Catalog, CatalogError, ServeError};
use basisdb_sql::session::{Output, execute};
use tokio::sync::{Barrier, Notify};

use super::WAIT_LIMIT;
use super::cluster::Cluster;
use super::versioned::ALL;
use crate::service::KvApi;
use crate::sql::request_of;
use crate::txn::admit;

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

/// Invariant: every transaction SQL commits reaches the store as written, so
/// the compares that validate a statement's reads are the ones applied.
/// Witness: a whole-table read compare, an absent-key compare, a put and a
/// range delete, carried through the Txn request and the node's admission.
#[test]
fn invariant_sql_transactions_survive_admission() -> Result<()> {
    let key = b"sql/r/t\x00k".to_vec();
    let txn = Txn {
        compares: vec![
            Compare { keys: keys::rows("t"), target: Target::Mod(8), result: CompareResult::Less },
            Compare {
                keys: keys::single(key.clone()),
                target: Target::Mod(0),
                result: CompareResult::Equal,
            },
        ],
        success: vec![
            Op::Put { key, value: Value::Bytes(b"row".to_vec()) },
            Op::DeleteRange { keys: keys::rows("u") },
        ],
        failure: Vec::new(),
    };
    let (admitted, _) = admit(&request_of(&txn)?)?;
    assert_eq!(txn, admitted.txn);
    let unbounded = Txn {
        compares: vec![Compare {
            keys: (Bound::Included(b"sql/".to_vec()), Bound::Unbounded),
            target: Target::Mod(1),
            result: CompareResult::Less,
        }],
        ..txn
    };
    assert!(matches!(request_of(&unbounded), Err(KvError::Internal(_))));
    Ok(())
}

/// One statement's view of a node: its snapshot waits until every racing
/// statement holds one, and its commit can wait for, or announce, another's.
struct Racing {
    api: Arc<KvApi>,
    snapshots: Arc<Barrier>,
    after: Option<Arc<Notify>>,
    committed: Option<Arc<Notify>>,
}

impl Catalog for Racing {
    async fn tables(&self) -> Result<BTreeSet<String>, CatalogError> {
        self.api.tables().await
    }

    async fn scan(&self, table: &str) -> Result<Vec<Segment>, CatalogError> {
        self.api.scan(table).await
    }
}

impl Kv for Racing {
    async fn snapshot(&self) -> Result<Box<dyn basisdb_sql::kv::Snapshot>, KvError> {
        let pin = self.api.snapshot().await;
        self.snapshots.wait().await;
        pin
    }

    async fn commit(&self, txn: Txn) -> Result<bool, KvError> {
        if let Some(after) = &self.after {
            after.notified().await;
        }
        let committed = self.api.commit(txn).await;
        if let Some(done) = &self.committed {
            done.notify_one();
        }
        committed
    }
}

/// Invariant: a statement that read the whole table does not commit over a
/// row inserted after its snapshot. Witness: a full-table UPDATE and an
/// INSERT that both take their snapshot first, with the INSERT committing
/// first. Exactly one commits, and the UPDATE is refused with `40001`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_full_table_update_conflicts_with_insert() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    run(&cluster, &ALL, "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT)").await?;
    run(&cluster, &ALL, "INSERT INTO t VALUES (1, 'a'), (2, 'b')").await?;
    let leader = cluster.group(&ALL).leader().await?;
    let api = cluster.apis[leader].clone();
    let (snapshots, inserted) = (Arc::new(Barrier::new(2)), Arc::new(Notify::new()));
    let insert = Racing {
        api: api.clone(),
        snapshots: snapshots.clone(),
        after: None,
        committed: Some(inserted.clone()),
    };
    let update = Racing { api, snapshots, after: Some(inserted), committed: None };
    let [insert_sql, update_sql] = ["INSERT INTO t VALUES (3, 'c')", "UPDATE t SET name = 'z'"]
        .map(|sql| basisdb_sql::parse(sql).map(|mut parsed| parsed.remove(0)));
    let (insert_sql, update_sql) = (insert_sql?, update_sql?);
    let racing =
        async { tokio::join!(execute(&insert, &insert_sql), execute(&update, &update_sql)) };
    let (inserted, updated) = tokio::time::timeout(WAIT_LIMIT, racing).await?;
    assert!(inserted.is_ok(), "{inserted:?}");
    let Err(refused) = updated else { bail!("both statements committed: {updated:?}") };
    assert_eq!("40001", refused.sqlstate(), "{refused}");
    let after = rows(run(&cluster, &ALL, "SELECT id, name FROM t ORDER BY id").await?)?;
    let names: Vec<Value> = after.into_iter().map(|row| row[1].clone()).collect();
    assert_eq!(vec![Value::Str("a".into()), Value::Str("b".into()), Value::Str("c".into())], names);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sql_reads_the_run_store_across_flushes_and_restarts() -> Result<()> {
    for encrypted in [false, true] {
        let dir = tempfile::tempdir()?;
        let mut cluster = if encrypted {
            let key = basisdb_crypto::ClusterKey::from_bytes(&[7; 32])?;
            let mut cluster = Cluster::start_encrypted(dir.path(), key, true).await?;
            cluster.launch(2)?;
            cluster
        } else {
            Cluster::start_runs(dir.path(), &[]).await?
        };
        run(&cluster, &ALL, "CREATE TABLE durable (id BIGINT PRIMARY KEY, v TEXT)").await?;
        for id in 0..30 {
            run(
                &cluster,
                &ALL,
                &format!("INSERT INTO durable VALUES ({id}, 'sql-confidential-value')"),
            )
            .await?;
        }
        run(&cluster, &ALL, "UPDATE durable SET v = 'updated' WHERE id = 7").await?;
        let query = "SELECT id, v FROM durable ORDER BY id";
        let expected = rows(run(&cluster, &ALL, query).await?)?;
        assert_eq!(expected.len(), 30);
        assert_eq!(expected[7], vec![Value::Int(7), Value::Str("updated".into())]);
        cluster = cluster.restart().await?;
        assert_eq!(rows(run(&cluster, &ALL, query).await?)?, expected);
        run(&cluster, &ALL, "DELETE FROM durable WHERE id = 7").await?;
        assert_eq!(rows(run(&cluster, &ALL, query).await?)?.len(), 29);
    }
    Ok(())
}
