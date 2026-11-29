//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{Result, bail};
use basisdb_columnar::exec::execute;
use basisdb_columnar::plan::Scalar;
use basisdb_columnar::segment::Segment;
use basisdb_sql::serve::Catalog;
use basisdb_sql::{SqlError, bind, lower, parse};
use tokio::sync::RwLock;

use super::cluster::Cluster;
use super::{request, wait_for_cluster_leader};
use crate::ingest::MAX_INGEST_BYTES;
use crate::tables::{SEAL_ROWS, SegmentCache};

/// Documents whose shape drifts: a number becomes a string, an object, an
/// array and a null, and a new field appears.
const DRIFTING: &str =
    "{\"i\":\"a\"}\n{\"i\":{\"n\":1}}\n{\"i\":[1,2]}\n{\"j\":true}\n{\"i\":null}\n";
/// One more numbered row than a sealed segment holds, then the drifting ones.
const ROWS: usize = SEAL_ROWS + 1 + 5;

/// The invariant: ingested rows are replicated state. Every replica holds and
/// seals the same rows, a new leader serves them after the old one dies, and
/// a snapshot carries them all. The witness is one full sealed segment plus a
/// tail of drifting shapes, counted on the leader through SQL, on a follower
/// after the leader's read index, on the replacement leader, and from a
/// snapshot file over the segment files the follower sealed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_ingested_rows_replicate_and_survive_snapshots() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 1).await?;
    let all = [0, 1, 2];

    // Small requests keep each entry quick to replicate in a debug build.
    let numbered: Vec<String> = (0..=SEAL_ROWS).map(|i| format!("{{\"i\":{i}}}\n")).collect();
    let mut bodies: Vec<String> = numbered.chunks(SEAL_ROWS / 8).map(<[String]>::concat).collect();
    bodies.push(DRIFTING.to_owned());
    for body in &bodies {
        let (_, status, reply) = on_leader(&cluster, &all, "POST", "ingest", body).await?;
        assert_eq!(200, status, "{reply}");
        assert!(reply.contains(&format!("\"rows\":{}", body.lines().count())), "{reply}");
    }
    for (table, body, message) in [
        ("docs", "{}\n[1]\n", "Line 2 is a JSON value but not an object."),
        ("Docs", "{}\n", "must match ^[a-z][a-z0-9_]{0,62}$"),
        ("docs", &"\n".repeat(MAX_INGEST_BYTES + 1), "1 MiB"),
        ("docs", &format!("{{{}}}\n", "\t".repeat(MAX_INGEST_BYTES - 3)), "log entry"),
    ] {
        let path = format!("/v1/tables/{table}/ingest");
        let (status, reply) = request(cluster.configs[0].client_addr, "POST", &path, body)?;
        assert_eq!(400, status, "{reply}");
        assert!(reply.contains(message), "{reply}");
    }
    let (leader, status, reply) = on_leader(&cluster, &all, "GET", "count", "").await?;
    assert_eq!((200, format!("{{\"rows\":{ROWS}}}")), (status, reply));
    assert_eq!(ROWS, sql_count(&*cluster.apis[leader], "docs").await?);
    let missing = parse("SELECT count(*) FROM missing")?;
    let tables = cluster.apis[leader].tables().await?;
    let unknown = bind(&missing[0], &|table| tables.contains(table)).unwrap_err();
    assert_eq!(("42P01", SqlError::UnknownTable("missing".into())), (unknown.sqlstate(), unknown));

    let follower = (0..3).find(|node| *node != leader).unwrap_or_default();
    cluster.runtimes[leader].read_index().await?;
    wait_for_rows(&cluster, follower).await?;
    assert_eq!(ROWS, rows(&cluster.apis[follower].tables, &cluster, follower).await?);
    let segment = |node: usize| {
        fs_err::read(cluster.configs[node].tables_dir().join("docs/segment-000000.arrow"))
    };
    assert_eq!(segment(leader)?, segment(follower)?, "replicas sealed different segments");

    cluster.kill(leader);
    let survivors = (0..3).filter(|node| *node != leader).collect::<Vec<_>>();
    let (_, status, reply) = on_leader(&cluster, &survivors, "GET", "count", "").await?;
    assert_eq!((200, format!("{{\"rows\":{ROWS}}}")), (status, reply));

    let snapshot = cluster.configs[follower].snapshot_dir();
    let Some((_, restored)) = crate::snapshot::read(&snapshot)? else {
        bail!("the follower took no snapshot");
    };
    assert_eq!(Some(ROWS), restored.tables.get("docs").map(Vec::len));
    let restored = RwLock::new(restored);
    let reopened = SegmentCache::new(cluster.configs[follower].tables_dir());
    let segments = reopened.scan("docs", &restored).await?;
    assert_eq!(ROWS, segments.iter().map(Segment::rows).sum::<usize>());
    Ok(())
}

/// `SELECT count(*)` on `table`, planned and run against the node's catalog.
async fn sql_count(catalog: &impl Catalog, table: &str) -> Result<usize> {
    let statement = parse(&format!("SELECT count(*) FROM {table}"))?;
    let tables: BTreeSet<String> = catalog.tables().await?;
    let plan = lower(&bind(&statement[0], &|name| tables.contains(name))?)?;
    let segments = catalog.scan(table).await?;
    let result = execute(&plan, &segments)?;
    match result.rows.as_slice() {
        [row] => match row.as_slice() {
            [Scalar::Int(count)] => Ok(usize::try_from(*count)?),
            other => bail!("count(*) returned {other:?}"),
        },
        other => bail!("count(*) returned {} rows", other.len()),
    }
}

/// Send a request for table `docs` to the leader among `nodes`, finding the
/// leader again while the reply says the node no longer leads. Returns the
/// node that answered, and its reply.
async fn on_leader(
    cluster: &Cluster,
    nodes: &[usize],
    method: &str,
    route: &str,
    body: &str,
) -> Result<(usize, u16, String)> {
    for _ in 0..10 {
        let leader = wait_for_cluster_leader(&cluster.runtimes, nodes).await?;
        let path = format!("/v1/tables/docs/{route}");
        let (status, reply) = request(cluster.configs[leader].client_addr, method, &path, body)?;
        if !reply.contains("not leader") && !reply.contains("leadership changed; retry") {
            return Ok((leader, status, reply));
        }
    }
    bail!("leadership kept moving")
}

/// The rows of `docs` that `cache` scans from `node`'s state.
async fn rows(cache: &SegmentCache, cluster: &Cluster, node: usize) -> Result<usize> {
    let segments = cache.scan("docs", &cluster.states[node]).await?;
    Ok(segments.iter().map(Segment::rows).sum())
}

async fn wait_for_rows(cluster: &Cluster, node: usize) -> Result<()> {
    for _ in 0..500 {
        let applied = cluster.states[node].read().await.tables.get("docs").map_or(0, Vec::len);
        if applied == ROWS {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("node {node} did not apply every ingested row")
}
