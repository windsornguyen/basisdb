//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use anyhow::{Result, bail};
use basisdb_columnar::segment::Segment;
use basisdb_mvcc::Value;
use basisdb_proto::generated::basisdb::kv::v1::TxnRequest;
use basisdb_sql::catalog::TableSchema;
use basisdb_sql::kv::Kv;
use basisdb_sql::serve::Catalog;
use basisdb_sql::session::{Output, execute};
use basisdb_sql::{SqlError, bind, parse};
use connectrpc::ErrorCode;
use tokio::sync::RwLock;

use super::cluster::Cluster;
use super::versioned::put;
use super::{request, until, wait_for_cluster_leader};
use crate::config::StoreConfig;
use crate::ingest::MAX_INGEST_BYTES;
use crate::range::RangeId;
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
    let client_id = register_session(&cluster, &all).await?;

    // Small requests keep each entry quick to replicate in a debug build.
    let numbered: Vec<String> = (0..=SEAL_ROWS).map(|i| format!("{{\"i\":{i}}}\n")).collect();
    let mut bodies: Vec<String> = numbered.chunks(SEAL_ROWS / 8).map(<[String]>::concat).collect();
    bodies.push(DRIFTING.to_owned());
    for (sequence, body) in (1..).zip(&bodies) {
        let path = ingest_path(client_id, sequence);
        let (_, status, reply) = deliver(&cluster, &all, "POST", &path, body).await?;
        assert_eq!(200, status, "{reply}");
        assert!(reply.contains(&format!("\"rows\":{}", body.lines().count())), "{reply}");
    }
    for (table, body, message) in [
        ("docs", "{}\n[1]\n", "Line 2 is a JSON value but not an object."),
        ("Docs", "{}\n", "must match ^[a-z][a-z0-9_]{0,62}$"),
        ("docs", &"\n".repeat(MAX_INGEST_BYTES + 1), "1 MiB"),
    ] {
        let path = format!("/v1/tables/{table}/ingest?client_id={client_id}&sequence=1");
        let (status, reply) = request(cluster.configs[0].client_addr, "POST", &path, body)?;
        assert_eq!(400, status, "{reply}");
        assert!(reply.contains(message), "{reply}");
    }
    let (leader, status, reply) = deliver(&cluster, &all, "GET", COUNT, "").await?;
    assert_eq!((200, format!("{{\"rows\":{ROWS}}}")), (status, reply));
    assert_eq!(ROWS, sql_count(&*cluster.apis[leader], "docs").await?);
    let missing = parse("SELECT count(*) FROM missing")?;
    let tables = cluster.apis[leader].tables().await?;
    let unknown =
        bind(&missing[0], &|table| tables.contains(table).then_some(TableSchema::Documents))
            .unwrap_err();
    assert_eq!(("42P01", SqlError::UnknownTable("missing".into())), (unknown.sqlstate(), unknown));

    let follower = (0..3).find(|node| *node != leader).unwrap_or_default();
    cluster.runtimes[leader].read_index().await?;
    wait_for_rows(&cluster, follower).await?;
    assert_eq!(ROWS, rows(&cluster.apis[follower].table_range().tables, &cluster, follower).await?);
    let segment = |node: usize| {
        fs_err::read(
            cluster.configs[node]
                .for_range(RangeId(1))
                .tables_dir()
                .join("docs/segment-000000.arrow"),
        )
    };
    assert_eq!(segment(leader)?, segment(follower)?, "replicas sealed different segments");

    cluster.kill(leader);
    let survivors = (0..3).filter(|node| *node != leader).collect::<Vec<_>>();
    let (_, status, reply) = deliver(&cluster, &survivors, "GET", COUNT, "").await?;
    assert_eq!((200, format!("{{\"rows\":{ROWS}}}")), (status, reply));

    let snapshot = cluster.configs[follower].for_range(RangeId(1)).snapshot_dir();
    let Some((_, restored)) = crate::snapshot::read(&snapshot)? else {
        bail!("the follower took no snapshot");
    };
    assert_eq!(Some(ROWS), restored.tables.get("docs").map(<[String]>::len));
    let restored = std::sync::Arc::new(RwLock::new(restored));
    let reopened = SegmentCache::new(cluster.configs[follower].for_range(RangeId(1)).tables_dir());
    let segments = reopened.scan("docs", &restored).await?;
    assert_eq!(ROWS, segments.iter().map(Segment::rows).sum::<usize>());
    Ok(())
}

/// The invariant: an ingest applies once per session sequence (§6.3). The
/// witness is the count after the committed request is sent again with its
/// sequence, which must replay the first reply and add no rows. The same
/// sequence with another body, an older sequence, an unknown session and a
/// request with no session are refused and add nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_retried_ingest_applies_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cluster = Cluster::start(dir.path(), 8192).await?;
    let all = [0, 1, 2];
    let client_id = register_session(&cluster, &all).await?;
    let send = |path: String, body: &'static str| {
        let cluster = &cluster;
        async move {
            let (_, status, reply) = deliver(cluster, &all, "POST", &path, body).await?;
            anyhow::Ok((status, reply))
        }
    };
    let count = || async {
        let (_, status, reply) = deliver(&cluster, &all, "GET", COUNT, "").await?;
        anyhow::Ok((status, reply))
    };

    let first = send(ingest_path(client_id, 1), DRIFTING).await?;
    assert_eq!(200, first.0, "{}", first.1);
    let retried = send(ingest_path(client_id, 1), DRIFTING).await?;
    assert_eq!((200, "{\"rows\":5}".to_owned()), count().await?);
    assert_eq!(first, retried);

    let reused = send(ingest_path(client_id, 1), "{}\n").await?;
    assert_eq!(409, reused.0, "{}", reused.1);
    assert!(reused.1.contains("sequence reused for different request"), "{}", reused.1);
    assert_eq!(200, send(ingest_path(client_id, 2), "{}\n").await?.0);
    let stale = send(ingest_path(client_id, 1), DRIFTING).await?;
    assert_eq!(409, stale.0, "{}", stale.1);
    assert!(stale.1.contains("stale client sequence"), "{}", stale.1);
    let unknown = send(ingest_path(client_id + 1, 1), "{}\n").await?;
    assert_eq!(400, unknown.0, "{}", unknown.1);
    assert!(unknown.1.contains("unknown client session"), "{}", unknown.1);
    let sessionless = send("/v1/tables/docs/ingest".to_owned(), "{}\n").await?;
    assert_eq!(400, sessionless.0, "{}", sessionless.1);
    assert!(sessionless.1.contains("client_id"), "{}", sessionless.1);
    assert_eq!((200, "{\"rows\":6}".to_owned()), count().await?);
    Ok(())
}

/// The invariant: table rows count against `max_store_bytes` like keys and
/// values, so the leader refuses an ingest that would pass the limit, and a
/// put once ingested rows fill the store. The witness is 6,000 ingested bytes
/// under an 8,192-byte limit: a 4,000-byte ingest and a 4,000-byte put are
/// refused with 6,000 bytes used, the table keeps its rows, and Status reports them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_full_store_refuses_ingests_and_puts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = StoreConfig { max_bytes: 8192, ..StoreConfig::default() };
    let cluster = Cluster::start_with(dir.path(), 8192, store, &[]).await?;
    let all = [0, 1, 2];
    let client_id = register_session(&cluster, &all).await?;
    let full = "database is full: 6000 of 8192 bytes";

    let filled =
        deliver(&cluster, &all, "POST", &ingest_path(client_id, 1), &documents(60)).await?;
    assert_eq!(200, filled.1, "{}", filled.2);
    let (leader, status, reply) =
        deliver(&cluster, &all, "POST", &ingest_path(client_id, 2), &documents(40)).await?;
    assert_eq!(429, status, "{reply}");
    assert!(reply.contains("resource_exhausted") && reply.contains(full), "{reply}");
    let more = TxnRequest { success: vec![put(b"full/b", &[2; 4000])], ..Default::default() };
    let refused =
        cluster.group(&all).call(|node| cluster.apis[node].txn_apply(more.clone())).await?;
    let error = refused.expect_err("a put past the limit is refused");
    assert_eq!(ErrorCode::ResourceExhausted, error.code, "{error:?}");
    assert_eq!(Some(full), error.message.as_deref());

    let (_, status, reply) = deliver(&cluster, &all, "GET", COUNT, "").await?;
    assert_eq!((200, "{\"rows\":60}".to_owned()), (status, reply));
    assert_eq!(6000, cluster.apis[leader].range_statuses().await?[0].store_bytes);
    Ok(())
}

/// `rows` JSON documents of 100 bytes each, one per line.
fn documents(rows: usize) -> String {
    format!("{{\"p\":\"{}\"}}\n", "x".repeat(92)).repeat(rows)
}

/// `SELECT count(*)` on `table`, run as the node's SQL listener runs it.
async fn sql_count(db: &(impl Catalog + Kv), table: &str) -> Result<usize> {
    let statement = parse(&format!("SELECT count(*) FROM {table}"))?;
    let output = execute(db, &statement[0]).await?;
    let Output::Rows { rows, .. } = output else { bail!("count(*) returned {output:?}") };
    match rows.as_slice() {
        [row] => match row.as_slice() {
            [Value::Int(count)] => Ok(usize::try_from(*count)?),
            other => bail!("count(*) returned {other:?}"),
        },
        other => bail!("count(*) returned {} rows", other.len()),
    }
}

const COUNT: &str = "/v1/tables/docs/count";

/// The route that ingests into `docs` as `sequence` of session `client_id`.
fn ingest_path(client_id: u64, sequence: u64) -> String {
    format!("/v1/tables/docs/ingest?client_id={client_id}&sequence={sequence}")
}

async fn register_session(cluster: &Cluster, nodes: &[usize]) -> Result<u64> {
    let path = "/basisdb.kv.v1.KvService/RegisterSession";
    let (_, status, reply) = deliver(cluster, nodes, "POST", path, "{}").await?;
    if status != 200 {
        bail!("RegisterSession failed: {reply}");
    }
    let session: serde_json::Value = serde_json::from_str(&reply)?;
    Ok(session["clientId"].as_str().unwrap_or_default().parse()?)
}

/// Send a request to the leader among `nodes`, unchanged to each new leader
/// while the reply says the node no longer leads, so an ingest keeps its
/// sequence. Returns the node that answered, and its reply.
async fn deliver(
    cluster: &Cluster,
    nodes: &[usize],
    method: &str,
    path: &str,
    body: &str,
) -> Result<(usize, u16, String)> {
    for _ in 0..10 {
        let leader = wait_for_cluster_leader(&cluster.runtimes, nodes).await?;
        let (status, reply) = request(cluster.configs[leader].client_addr, method, path, body)?;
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
    until(&[&cluster.runtimes[node]], || async {
        Ok(cluster.states[node].read().await.tables.get("docs").map_or(0, <[String]>::len) == ROWS)
    })
    .await
}
