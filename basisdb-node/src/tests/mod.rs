//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use basisdb_core::SharedString;
use basisdb_storage::StorageOptions;
use connectrpc::{ConnectError, ErrorCode};
use tokio::net::TcpListener;
use tokio::sync::RwLock;

use crate::RaftKey;
use crate::command::{KvApplyResult, KvCommand, KvEntry, KvState};
use crate::config::{NodeConfig, StoreConfig};
use crate::incarnation::{Durability, Slot};
use crate::range::Ranges;
use crate::runtime::RaftRuntime;
use crate::service::{KvApi, kv_app};
use crate::transport::raft_app;
use crate::v1::{KvName, MAX_VALUE_BYTES};

mod atomic;
mod auth;
mod cluster;
mod codec;
mod compaction;
mod descriptor_cap;
mod encryption;
mod fields;
mod group;
mod image;
mod incarnation;
mod leader;
mod listener;
mod ranges;
mod ready;
mod recover;
mod retention;
mod retention_model;
mod rollback_ranges;
mod runtime;
mod session_model;
mod snapshot;
mod sql;
mod store_model;
mod streams;
mod table_cache;
mod tables;
mod tls;
mod txn_refs;
mod unknown_sender;
mod versioned;
mod watch;
mod watch_model;

/// Outer hang guard for every event-driven test wait.
const WAIT_LIMIT: Duration = Duration::from_secs(60);

#[tokio::test]
async fn invariant_committed_failure_is_idempotent() -> Result<()> {
    let mut state = KvState::new();
    let client_one = registered_client(&mut state, 1).await?;
    let client_two = registered_client(&mut state, 2).await?;
    state.apply(3, entry(put_command(client_one, 1, false))).await?;

    assert!(state.apply(4, entry(put_command(client_one, 2, true))).await.is_err());
    state
        .apply(
            5,
            entry(KvCommand::Delete {
                client_id: client_two,
                sequence: 1,
                namespace: "test".to_owned(),
                key: "key".to_owned(),
                if_match: String::new(),
            }),
        )
        .await?;

    assert!(state.apply(6, entry(put_command(client_one, 2, true))).await.is_err());
    assert!(state.record(&KvName::new("test", "key")?).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn invariant_oversized_values_never_enter_the_state_machine() -> Result<()> {
    let mut state = KvState::new();
    let client_id = registered_client(&mut state, 1).await?;
    let mut command = put_command(client_id, 1, false);
    if let KvCommand::Put { body, .. } = &mut command {
        *body = vec![0; MAX_VALUE_BYTES + 1];
    }

    assert!(state.apply(2, entry(command)).await.is_err());
    assert_eq!(0, state.store.bytes());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_mutation_sequence_identifies_exact_request() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = test_config(dir.path());
    let (ranges, runtime, _) = Ranges::open_first(&config).await?;
    let api = Arc::new(KvApi::new(ranges.clone()));
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(axum::serve(listener, kv_app(api)).into_future());
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;

    let (status, body) = post_json(addr, "RegisterSession", "{}")?;
    assert_eq!(200, status);
    assert!(body.contains("\"clientId\":\"1\""));

    let put_one = r#"{"clientId":"1","sequence":"1","namespace":"jepsen","key":"register","body":"MQ==","ifNoneMatch":true}"#;
    let (status, created) = post_json(addr, "Put", put_one)?;
    assert_eq!(200, status);
    assert_eq!((200, created.clone()), post_json(addr, "Put", put_one)?);
    let etag = serde_json::from_str::<serde_json::Value>(&created)?["etag"].clone();

    let changed = r#"{"clientId":"1","sequence":"1","namespace":"jepsen","key":"register","body":"Mg==","ifNoneMatch":true}"#;
    assert_eq!(409, post_json(addr, "Put", changed)?.0);

    let create_again = r#"{"clientId":"1","sequence":"2","namespace":"jepsen","key":"register","body":"Mg==","ifNoneMatch":true}"#;
    assert_eq!(400, post_json(addr, "Put", create_again)?.0);

    let replace = serde_json::json!({"clientId":"1","sequence":"3","namespace":"jepsen","key":"register","body":"Mg==","ifMatch":etag}).to_string();
    assert_eq!(200, post_json(addr, "Put", &replace)?.0);

    let (status, body) = post_json(addr, "Get", r#"{"namespace":"jepsen","key":"register"}"#)?;
    assert_eq!(200, status);
    assert!(body.contains("\"body\":\"Mg==\""));

    let (status, body) = post_json(addr, "ListNamespaces", r#"{"limit":1}"#)?;
    assert_eq!(200, status);
    let namespaces: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(namespaces["namespaces"][0]["name"], "jepsen");
    assert_eq!(namespaces["namespaces"][0]["keyCount"], "1");
    let (status, body) = post_json(addr, "List", r#"{"namespace":"jepsen","prefix":"reg"}"#)?;
    assert_eq!(200, status);
    let listing: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(listing["entries"][0]["key"], "register");
    assert!(listing["entries"][0].get("body").is_none());
    assert_eq!(400, post_json(addr, "List", r#"{"namespace":"jepsen","limit":101}"#)?.0);

    let stale_etag = serde_json::json!({"clientId":"1","sequence":"4","namespace":"jepsen","key":"register","body":"Mw==","ifMatch":etag}).to_string();
    assert_eq!(400, post_json(addr, "Put", &stale_etag)?.0);

    server.abort();
    driver.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_restart_recovers_committed_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = test_config(dir.path());
    let (_, runtime, state) = Ranges::open_first(&config).await?;
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;

    let client_id = match runtime.propose(KvCommand::RegisterSession).await? {
        KvApplyResult::RegisterSession(response) => response.client_id,
        _ => {
            bail!("session proposal returned the wrong result")
        }
    };
    let first = runtime
        .propose(KvCommand::Put {
            client_id,
            sequence: 1,
            namespace: "test".to_owned(),
            key: "key".to_owned(),
            body: b"value".to_vec(),
            if_match: String::new(),
            if_none_match: false,
        })
        .await?;
    let KvApplyResult::Put(first) = first else { bail!("put proposal returned the wrong result") };

    let second = runtime
        .propose(KvCommand::Put {
            client_id,
            sequence: 2,
            namespace: "test".to_owned(),
            key: "key".to_owned(),
            body: b"replacement".to_vec(),
            if_match: first.etag,
            if_none_match: false,
        })
        .await?;
    let KvApplyResult::Put(second) = second else {
        bail!("put proposal returned the wrong result")
    };

    runtime.stop();
    driver.await??;
    drop(runtime);
    drop(state);

    let (_, recovered, recovered_state) = Ranges::open_first(&config).await?;
    let recovered_driver = tokio::spawn(recovered.clone().run());
    wait_for_runtime_leader(&recovered).await?;
    recovered.read_index().await?;

    let state = recovered_state.read().await;
    let record = state
        .record(&KvName::new("test", "key")?)
        .await?
        .ok_or_else(|| anyhow::anyhow!("recovered key is missing"))?;
    assert_eq!(b"replacement", record.body.as_slice());
    assert_eq!(second.etag, record.etag);

    recovered_driver.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_sorted_runs_and_wal_recover_a_crashed_node() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut config = test_config(&dir.path().join("node"));
    config.run_store_dir = Some(dir.path().join("runs"));
    config.snapshot_entries = 3;
    let (_, runtime, _) = Ranges::open_first(&config).await?;
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;
    let client_id = registered_session(&runtime).await?;
    let KvApplyResult::Put(first) = runtime.propose(put_command(client_id, 1, false)).await? else {
        bail!("unexpected put response");
    };
    let snapshot_dir = runtime.config().snapshot_dir();
    tokio::time::timeout(WAIT_LIMIT, async {
        while !crate::snapshot::read(&snapshot_dir, None).ok().flatten().is_some_and(
            |(meta, state)| meta.index >= first.generation && state.snapshot_runs.is_some(),
        ) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    runtime.stop();
    driver.await??;
    drop(runtime);

    config.snapshot_entries = u64::MAX;
    let (_, runtime, state) = Ranges::open_first(&config).await?;
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;
    let name = KvName::new("test", "key")?;
    assert_eq!(state.read().await.record(&name).await?.unwrap().generation, first.generation);
    let mut tail = put_command(client_id, 2, false);
    if let KvCommand::Put { key, body, .. } = &mut tail {
        "tail".clone_into(key);
        *body = b"wal".to_vec();
    }
    runtime.propose(tail.clone()).await?;
    runtime.crash();
    driver.await??;
    drop(runtime);

    let (_, recovered, state) = Ranges::open_first(&config).await?;
    let tail_name = KvName::new("test", "tail")?;
    assert!(state.read().await.record(&tail_name).await?.is_none(), "tail is only in the WAL");
    let driver = tokio::spawn(recovered.clone().run());
    wait_for_runtime_leader(&recovered).await?;
    recovered.read_index().await?;
    let record = state.read().await.record(&tail_name).await?.unwrap();
    assert_eq!(record.body, b"wal");
    let KvApplyResult::Put(retry) = recovered.propose(tail).await? else {
        bail!("unexpected retry response");
    };
    assert_eq!(retry.generation, record.generation);
    assert_eq!(state.read().await.store.bytes(), 0, "the memory store stays empty");
    recovered.stop();
    driver.await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_three_nodes_replicate_and_fail_over() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut listeners = Vec::new();
    for _ in 0..3 {
        listeners.push(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    }
    let peers = listeners
        .iter()
        .enumerate()
        .map(|(id, listener)| Ok((Slot(u32::try_from(id)?), listener.local_addr()?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let key = RaftKey::from_hex(&"01".repeat(32))?;
    let mut states = Vec::new();
    let mut runtimes = Vec::new();
    let mut servers = Vec::new();
    let mut drivers = Vec::new();

    for (id, listener) in listeners.into_iter().enumerate() {
        let slot = Slot(u32::try_from(id)?);
        let config = NodeConfig {
            tls: None,
            encryption: None,
            slot,
            listen: std::net::Ipv4Addr::LOCALHOST.into(),
            client_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            raft_addr: listener.local_addr()?,
            peers: peers.clone(),
            client_peers: BTreeMap::new(),
            raft_key: key.clone(),
            run_store_dir: None,
            retention: Vec::new(),
            storage: StorageOptions {
                name: SharedString::literal("test"),
                data_dir: SharedString::from(dir.path().join(id.to_string()).to_string_lossy()),
            },
            consensus: crate::raft_config(slot),
            durability: Durability::Stable,
            join: false,
            split_keys: Vec::new(),
            snapshot_entries: 8192,
            snapshot_catch_up_entries: 0,
            auth: crate::ClientAuth::Open,
            sql_addr: None,
            snapshot_chunk_delay: Duration::ZERO,
            store: StoreConfig::default(),
        };
        let (ranges, runtime, state) = Ranges::open_first(&config).await?;
        servers.push(tokio::spawn(axum::serve(listener, raft_app(ranges)).into_future()));
        drivers.push(tokio::spawn(runtime.clone().run()));
        states.push(state);
        runtimes.push(runtime);
    }

    let leader = wait_for_cluster_leader(&runtimes, &[0, 1, 2]).await?;
    let client_id = registered_session(&runtimes[leader]).await?;
    let put = runtimes[leader].propose(put_command(client_id, 1, false)).await?;
    let KvApplyResult::Put(put) = put else { bail!("put proposal returned the wrong result") };
    wait_for_replicated_key(&runtimes, &states).await?;

    drivers[leader].abort();
    servers[leader].abort();
    let survivors = (0..3).filter(|node| *node != leader).collect::<Vec<_>>();
    let replacement = wait_for_cluster_leader(&runtimes, &survivors).await?;
    runtimes[replacement].read_index().await?;
    let state = states[replacement].read().await;
    let record = state
        .record(&KvName::new("test", "key")?)
        .await?
        .ok_or_else(|| anyhow::anyhow!("replacement leader is missing the replicated key"))?;
    assert_eq!(b"value", record.body.as_slice());
    assert_eq!(put.etag, record.etag);
    assert_eq!(put.generation, record.generation);
    drop(state);

    for task in drivers {
        task.abort();
    }
    for task in servers {
        task.abort();
    }
    Ok(())
}

fn test_config(path: &std::path::Path) -> NodeConfig {
    let slot = Slot(0);
    let client_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 19_090));
    let raft_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 19_091));
    NodeConfig {
        tls: None,
        encryption: None,
        slot,
        listen: std::net::Ipv4Addr::LOCALHOST.into(),
        client_addr,
        raft_addr,
        peers: std::collections::BTreeMap::from([(slot, raft_addr)]),
        client_peers: std::collections::BTreeMap::from([(slot, client_addr)]),
        raft_key: RaftKey::from_hex(&"01".repeat(32)).unwrap(),
        run_store_dir: None,
        retention: Vec::new(),
        storage: StorageOptions {
            name: SharedString::literal("test"),
            data_dir: SharedString::from(path.to_string_lossy()),
        },
        consensus: crate::raft_config(slot),
        durability: Durability::Stable,
        join: false,
        split_keys: Vec::new(),
        snapshot_entries: 8192,
        snapshot_catch_up_entries: 0,
        auth: crate::ClientAuth::Open,
        sql_addr: None,
        snapshot_chunk_delay: Duration::ZERO,
        store: StoreConfig::default(),
    }
}

/// A follower's refusal, so the command was never proposed.
fn not_leader(error: &ConnectError) -> bool {
    error.message.as_deref().is_some_and(|message| message.starts_with("not leader"))
}

/// A leader change or a timeout cut the proposal off, so it may still commit.
fn outcome_unknown(error: &ConnectError) -> bool {
    matches!(error.code, ErrorCode::Unavailable | ErrorCode::Aborted)
}

fn entry(command: KvCommand) -> KvEntry {
    KvEntry { at_ms: 0, command }
}

async fn registered_client(state: &mut KvState, index: u64) -> Result<u64> {
    match state.apply(index, entry(KvCommand::RegisterSession)).await? {
        KvApplyResult::RegisterSession(response) => Ok(response.client_id),
        _ => {
            bail!("session command returned the wrong result")
        }
    }
}

async fn registered_session(runtime: &RaftRuntime) -> Result<u64> {
    match runtime.propose(KvCommand::RegisterSession).await? {
        KvApplyResult::RegisterSession(response) => Ok(response.client_id),
        _ => {
            bail!("session proposal returned the wrong result")
        }
    }
}

fn put_command(client_id: u64, sequence: u64, if_none_match: bool) -> KvCommand {
    KvCommand::Put {
        client_id,
        sequence,
        namespace: "test".to_owned(),
        key: "key".to_owned(),
        body: b"value".to_vec(),
        if_match: String::new(),
        if_none_match,
    }
}

async fn wait_for_runtime_leader(runtime: &RaftRuntime) -> Result<()> {
    let mut status = runtime.status();
    let elected = status.wait_for(|status| status.role == "leader");
    tokio::time::timeout(WAIT_LIMIT, elected).await??;
    Ok(())
}

async fn wait_for_cluster_leader(runtimes: &[Arc<RaftRuntime>], nodes: &[usize]) -> Result<usize> {
    let elected = until_status(runtimes, nodes, || {
        let mut leaders = nodes.iter().filter(|node| runtimes[**node].mode() == "leader");
        match (leaders.next(), leaders.next()) {
            (Some(leader), None) => Some(*leader),
            _ => None,
        }
    });
    tokio::time::timeout(WAIT_LIMIT, elected)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Raft cluster did not elect exactly one leader"))
}

/// Wait until `check` holds, checking again whenever any of `runtimes` publishes a status.
pub(super) async fn until<Fut>(
    runtimes: &[&RaftRuntime],
    mut check: impl FnMut() -> Fut,
) -> Result<()>
where
    Fut: Future<Output = Result<bool>>,
{
    let mut statuses: Vec<_> = runtimes.iter().map(|runtime| runtime.status()).collect();
    let held = async {
        loop {
            for status in &mut statuses {
                status.borrow_and_update();
            }
            if check().await? {
                return Ok::<(), anyhow::Error>(());
            }
            let changes = statuses.iter_mut().map(|status| Box::pin(status.changed()));
            futures_util::future::select_all(changes).await.0?;
        }
    };
    tokio::time::timeout(WAIT_LIMIT, held).await?
}

/// Evaluate `check` after every turn any of `nodes` publishes, until it yields a value.
async fn until_status<T>(
    runtimes: &[Arc<RaftRuntime>],
    nodes: &[usize],
    mut check: impl FnMut() -> Option<T>,
) -> Option<T> {
    let mut statuses: Vec<_> = nodes.iter().map(|node| runtimes[*node].status()).collect();
    loop {
        for status in &mut statuses {
            status.borrow_and_update();
        }
        if let Some(value) = check() {
            return Some(value);
        }
        let changes = statuses.iter_mut().map(|status| Box::pin(status.changed()));
        if futures_util::future::select_all(changes).await.0.is_err() {
            return None;
        }
    }
}

async fn wait_for_replicated_key(
    runtimes: &[Arc<RaftRuntime>],
    states: &[Arc<RwLock<KvState>>],
) -> Result<()> {
    let name = KvName::new("test", "key")?;
    let nodes: Vec<usize> = (0..runtimes.len()).collect();
    let replicated = until_status(runtimes, &nodes, || {
        states
            .iter()
            .all(|state| {
                state.try_read().is_ok_and(|state| {
                    state
                        .store
                        .get(&name.store_key(), state.store.applied())
                        .is_ok_and(|record| record.is_some())
                })
            })
            .then_some(())
    });
    tokio::time::timeout(WAIT_LIMIT, replicated)
        .await?
        .ok_or_else(|| anyhow::anyhow!("committed key did not reach every state machine"))
}

fn post_json(addr: SocketAddr, method: &str, body: &str) -> Result<(u16, String)> {
    request(addr, "POST", &format!("/basisdb.kv.v1.KvService/{method}"), body)
}

fn request(addr: SocketAddr, method: &str, path: &str, body: &str) -> Result<(u16, String)> {
    request_with(addr, method, path, "", body)
}

/// `headers` is empty or CRLF-terminated header lines.
fn request_with(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &str,
    body: &str,
) -> Result<(u16, String)> {
    let mut stream = std::net::TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let request = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         {headers}\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    );
    stream.write_all(request.as_bytes())?;

    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let Some((head, body)) = response.split_once("\r\n\r\n") else {
        bail!("HTTP response missing header separator");
    };
    let Some(status) = head.lines().next().and_then(|line| line.split_whitespace().nth(1)) else {
        bail!("HTTP response missing status");
    };
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(body)?
    } else {
        body.to_owned()
    };
    Ok((status.parse()?, body))
}

fn decode_chunked(mut body: &str) -> Result<String> {
    let mut decoded = String::new();
    loop {
        let Some((len, rest)) = body.split_once("\r\n") else {
            bail!("chunk missing length");
        };
        let len = usize::from_str_radix(len.trim(), 16)?;
        if len == 0 {
            return Ok(decoded);
        }
        if rest.len() < len + 2 {
            bail!("chunk shorter than declared length");
        }
        decoded.push_str(&rest[..len]);
        body = &rest[len + 2..];
    }
}
