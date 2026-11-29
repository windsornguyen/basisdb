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
use fs_err as fs;
use object_store::memory::InMemory;
use tokio::net::TcpListener;
use tokio::sync::RwLock;

use crate::RaftKey;
use crate::command::{KvApplyResult, KvCommand, KvEntry, KvName, KvState, MAX_VALUE_BYTES};
use crate::config::NodeConfig;
use crate::incarnation::{Durability, IncarnationStore, MemberId, Rollback, Slot};
use crate::runtime::RaftRuntime;
use crate::service::{KvApi, kv_app};
use crate::transport::raft_app;

#[test]
fn invariant_committed_failure_is_idempotent() -> Result<()> {
    let mut state = KvState::new();
    let client_one = registered_client(&mut state)?;
    let client_two = registered_client(&mut state)?;
    state.apply(entry(put_command(client_one, 1, false)))?;

    assert!(state.apply(entry(put_command(client_one, 2, true))).is_err());
    state.apply(entry(KvCommand::Delete {
        client_id: client_two,
        sequence: 1,
        namespace: "test".to_owned(),
        key: "key".to_owned(),
        if_match: String::new(),
    }))?;

    assert!(state.apply(entry(put_command(client_one, 2, true))).is_err());
    assert!(!state.entries.contains_key(&KvName::new("test", "key")?));
    Ok(())
}

#[test]
fn invariant_oversized_values_never_enter_the_state_machine() -> Result<()> {
    let mut state = KvState::new();
    let client_id = registered_client(&mut state)?;
    let mut command = put_command(client_id, 1, false);
    if let KvCommand::Put { body, .. } = &mut command {
        *body = vec![0; MAX_VALUE_BYTES + 1];
    }

    assert!(state.apply(entry(command)).is_err());
    assert!(state.entries.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_mutation_sequence_identifies_exact_request() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = test_config(dir.path());
    let state = Arc::new(RwLock::new(KvState::new()));
    let runtime = Arc::new(RaftRuntime::open(config.clone(), state.clone()).await?);
    let api = Arc::new(KvApi::new(state, runtime.clone()));
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(axum::serve(listener, kv_app(api)).into_future());
    let driver = tokio::spawn(runtime.run());
    wait_for_leader(addr).await?;

    let (status, body) = post_json(addr, "RegisterSession", "{}")?;
    assert_eq!(200, status);
    assert!(body.contains("\"clientId\":\"1\""));

    let put_one = r#"{"clientId":"1","sequence":"1","namespace":"jepsen","key":"register","body":"MQ==","ifNoneMatch":true}"#;
    assert_eq!(200, post_json(addr, "Put", put_one)?.0);
    assert_eq!(200, post_json(addr, "Put", put_one)?.0);

    let changed = r#"{"clientId":"1","sequence":"1","namespace":"jepsen","key":"register","body":"Mg==","ifNoneMatch":true}"#;
    assert_eq!(409, post_json(addr, "Put", changed)?.0);

    let create_again = r#"{"clientId":"1","sequence":"2","namespace":"jepsen","key":"register","body":"Mg==","ifNoneMatch":true}"#;
    assert_eq!(400, post_json(addr, "Put", create_again)?.0);

    let replace = r#"{"clientId":"1","sequence":"3","namespace":"jepsen","key":"register","body":"Mg==","ifMatch":"\"c9-1\""}"#;
    assert_eq!(200, post_json(addr, "Put", replace)?.0);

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

    let stale_etag = r#"{"clientId":"1","sequence":"4","namespace":"jepsen","key":"register","body":"Mw==","ifMatch":"\"c9-1\""}"#;
    assert_eq!(400, post_json(addr, "Put", stale_etag)?.0);

    server.abort();
    driver.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_restart_recovers_committed_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = test_config(dir.path());
    let state = Arc::new(RwLock::new(KvState::new()));
    let runtime = Arc::new(RaftRuntime::open(config.clone(), state.clone()).await?);
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;

    let client_id = match runtime.propose(KvCommand::RegisterSession).await? {
        KvApplyResult::RegisterSession(response) => response.client_id,
        KvApplyResult::Put(_) | KvApplyResult::Delete(_) | KvApplyResult::SetPeer => {
            bail!("session proposal returned the wrong result")
        }
    };
    runtime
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

    runtime
        .propose(KvCommand::Put {
            client_id,
            sequence: 2,
            namespace: "test".to_owned(),
            key: "key".to_owned(),
            body: b"replacement".to_vec(),
            if_match: "\"c9-1\"".to_owned(),
            if_none_match: false,
        })
        .await?;

    driver.abort();
    let _ = driver.await;
    drop(runtime);
    drop(state);

    let recovered_state = Arc::new(RwLock::new(KvState::new()));
    let recovered = Arc::new(RaftRuntime::open(config, recovered_state.clone()).await?);
    let recovered_driver = tokio::spawn(recovered.clone().run());
    wait_for_runtime_leader(&recovered).await?;
    recovered.read_index().await?;

    let state = recovered_state.read().await;
    let record = state
        .entries
        .get(&KvName::new("test", "key")?)
        .ok_or_else(|| anyhow::anyhow!("recovered key is missing"))?;
    assert_eq!(b"replacement", record.body.as_slice());
    assert_eq!("\"c9-2\"", record.etag);

    recovered_driver.abort();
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
        let state = Arc::new(RwLock::new(KvState::new()));
        let config = NodeConfig {
            slot,
            client_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            raft_addr: listener.local_addr()?,
            peers: peers.clone(),
            raft_key: key.clone(),
            storage: StorageOptions {
                name: SharedString::literal("test"),
                data_dir: SharedString::from(dir.path().join(id.to_string()).to_string_lossy()),
            },
            consensus: crate::raft_config(slot),
            durability: Durability::Stable,
            join: false,
            snapshot_entries: 8192,
        };
        let runtime = Arc::new(RaftRuntime::open(config, state.clone()).await?);
        servers.push(tokio::spawn(axum::serve(listener, raft_app(runtime.clone())).into_future()));
        drivers.push(tokio::spawn(runtime.clone().run()));
        states.push(state);
        runtimes.push(runtime);
    }

    let leader = wait_for_cluster_leader(&runtimes, &[0, 1, 2]).await?;
    let client_id = registered_session(&runtimes[leader]).await?;
    runtimes[leader].propose(put_command(client_id, 1, false)).await?;
    wait_for_replicated_key(&states).await?;

    drivers[leader].abort();
    servers[leader].abort();
    let survivors = (0..3).filter(|node| *node != leader).collect::<Vec<_>>();
    let replacement = wait_for_cluster_leader(&runtimes, &survivors).await?;
    runtimes[replacement].read_index().await?;
    let state = states[replacement].read().await;
    let record = state
        .entries
        .get(&KvName::new("test", "key")?)
        .ok_or_else(|| anyhow::anyhow!("replacement leader is missing the replicated key"))?;
    assert_eq!(b"value", record.body.as_slice());
    assert_eq!("\"c9-1\"", record.etag);
    assert_eq!(1, record.generation);
    drop(state);

    for task in drivers {
        task.abort();
    }
    for task in servers {
        task.abort();
    }
    Ok(())
}

/// A clean shutdown's proof resumes one boot as the same member; a second boot
/// from the same epoch finds the proof consumed and must rejoin as a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_clean_shutdown_resumes_exactly_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 1).await?.remove(0);
    let node = Running::boot(config.clone()).await?;
    wait_for_runtime_leader(&node.runtime).await?;
    let client_id = registered_session(&node.runtime).await?;
    node.runtime.propose(put_command(client_id, 1, false)).await?;
    let runtime = node.stop().await;
    runtime.shutdown().await?;
    drop(runtime);
    let epoch = dir.path().join("epoch");
    copy_dir(&data_dir(&config), &epoch)?;

    let resumed = Running::boot(config.clone()).await?;
    assert_eq!(MemberId::first(Slot(0)), resumed.runtime.member());
    wait_for_runtime_leader(&resumed.runtime).await?;
    resumed.runtime.read_index().await?;
    assert!(resumed.state.read().await.entries.contains_key(&KvName::new("test", "key")?));
    drop(resumed.stop().await);

    fs::remove_dir_all(data_dir(&config))?;
    copy_dir(&epoch, &data_dir(&config))?;
    let rebooted = Running::boot(config.clone()).await?;
    assert_eq!(MemberId::new(Slot(0), 2), rebooted.runtime.member());
    assert!(data_dir(&config).join("stale-1/raft").exists());
    wait_for_mode(&rebooted.runtime, "quorum lost: members {0} restarted without stable state")
        .await?;
    drop(rebooted.stop().await);
    Ok(())
}

/// Fresh rollback-mode nodes form a cluster; a member restored from an earlier
/// copy of its disk rejoins as incarnation 2 and replaces its old identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_rolled_back_member_is_replaced() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let configs = rollback_configs(dir.path(), &Arc::new(InMemory::new()), 3).await?;
    let mut nodes = Vec::new();
    for config in &configs {
        nodes.push(Some(Running::boot(config.clone()).await?));
    }
    let runtimes = nodes.iter().flatten().map(|node| node.runtime.clone()).collect::<Vec<_>>();
    let leader = wait_for_cluster_leader(&runtimes, &[0, 1, 2]).await?;
    let client_id = registered_session(&runtimes[leader]).await?;
    runtimes[leader].propose(put_command(client_id, 1, false)).await?;
    let states = nodes.iter().flatten().map(|node| node.state.clone()).collect::<Vec<_>>();
    wait_for_replicated_key(&states).await?;

    let victim = (leader + 1) % 3;
    let stopped = nodes[victim].take().ok_or_else(|| anyhow::anyhow!("victim is not running"))?;
    drop(stopped.stop().await);
    let epoch = dir.path().join("epoch");
    copy_dir(&data_dir(&configs[victim]), &epoch)?;
    let mut replace = put_command(client_id, 2, false);
    if let KvCommand::Put { body, .. } = &mut replace {
        *body = b"after the epoch".to_vec();
    }
    runtimes[leader].propose(replace).await?;
    fs::remove_dir_all(data_dir(&configs[victim]))?;
    copy_dir(&epoch, &data_dir(&configs[victim]))?;

    let rejoined = Running::boot(configs[victim].clone()).await?;
    let slot = Slot(u32::try_from(victim)?);
    assert_eq!(MemberId::new(slot, 2), rejoined.runtime.member());
    let mut expected = (0..3u32).map(|slot| MemberId::first(Slot(slot)).node()).collect::<Vec<_>>();
    expected[victim] = MemberId::new(slot, 2).node();
    wait_for_voters(&runtimes[leader], &expected).await?;
    wait_for_stale_removed(&data_dir(&configs[victim])).await?;
    wait_for_body(&rejoined.state, b"after the epoch").await?;
    drop(rejoined.stop().await);
    for node in nodes.into_iter().flatten() {
        drop(node.stop().await);
    }
    Ok(())
}

/// One node's driver and servers, aborted together to simulate a crash.
struct Running {
    runtime: Arc<RaftRuntime>,
    state: Arc<RwLock<KvState>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Running {
    async fn boot(config: NodeConfig) -> Result<Self> {
        let raft = TcpListener::bind(config.raft_addr).await?;
        let client = TcpListener::bind(config.client_addr).await?;
        let state = Arc::new(RwLock::new(KvState::new()));
        let runtime = Arc::new(RaftRuntime::open(config.clone(), state.clone()).await?);
        let api = Arc::new(KvApi::new(state.clone(), runtime.clone()));
        let raft_app = raft_app(runtime.clone());
        let driver = runtime.clone();
        let tasks = vec![
            tokio::spawn(async move { drop(axum::serve(raft, raft_app).await) }),
            tokio::spawn(async move { drop(axum::serve(client, kv_app(api)).await) }),
            tokio::spawn(async move { drop(driver.run().await) }),
        ];
        Ok(Self { runtime, state, tasks })
    }

    /// Abort every task and return the runtime, which no task holds any more.
    async fn stop(self) -> Arc<RaftRuntime> {
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks {
            let _ = task.await;
        }
        self.runtime
    }
}

async fn rollback_configs(
    dir: &std::path::Path,
    store: &Arc<InMemory>,
    size: u32,
) -> Result<Vec<NodeConfig>> {
    let mut addrs = Vec::new();
    for _ in 0..size {
        addrs.push((free_addr().await?, free_addr().await?));
    }
    let peers =
        (0..size).map(Slot).zip(addrs.iter().map(|addr| addr.0)).collect::<BTreeMap<_, _>>();
    let client_peers = (0..size).map(Slot).zip(addrs.iter().map(|addr| addr.1)).collect();
    let rollback = Rollback {
        counter: IncarnationStore::new(store.clone(), "counters".into(), "test".to_owned()),
        client_peers,
    };
    let mut configs = Vec::new();
    for (slot, (raft_addr, client_addr)) in (0..size).map(Slot).zip(addrs) {
        let mut config = test_config(&dir.join(slot.to_string()));
        config.slot = slot;
        config.raft_addr = raft_addr;
        config.client_addr = client_addr;
        config.peers.clone_from(&peers);
        config.consensus = crate::raft_config(slot);
        config.durability = Durability::Rollback(rollback.clone());
        configs.push(config);
    }
    Ok(configs)
}

async fn free_addr() -> Result<SocketAddr> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?.local_addr()?)
}

fn data_dir(config: &NodeConfig) -> std::path::PathBuf {
    std::path::PathBuf::from(config.storage.data_dir.as_str())
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to.join(entry.file_name()))?;
        } else {
            fs::copy(entry.path(), to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

async fn wait_for_mode(runtime: &RaftRuntime, prefix: &str) -> Result<()> {
    for _ in 0..300 {
        if runtime.mode().await.starts_with(prefix) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("mode never became `{prefix}`, it is `{}`", runtime.mode().await)
}

async fn wait_for_voters(runtime: &RaftRuntime, expected: &[basisdb_raft::NodeId]) -> Result<()> {
    for _ in 0..1000 {
        let configuration = runtime.configuration().await;
        let voters = configuration.voters().collect::<Vec<_>>();
        if !configuration.is_joint() && voters == expected {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("voters never became {expected:?}: {:?}", runtime.configuration().await)
}

async fn wait_for_body(state: &RwLock<KvState>, body: &[u8]) -> Result<()> {
    let name = KvName::new("test", "key")?;
    for _ in 0..500 {
        if state.read().await.entries.get(&name).is_some_and(|record| record.body == body) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("the rejoined member never received the write it missed")
}

async fn wait_for_stale_removed(dir: &std::path::Path) -> Result<()> {
    for _ in 0..500 {
        if !dir.join("stale-1").exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("stale state outlived the member's voting entry")
}

fn test_config(path: &std::path::Path) -> NodeConfig {
    let slot = Slot(0);
    let raft_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 19_091));
    NodeConfig {
        slot,
        client_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 19_090)),
        raft_addr,
        peers: std::collections::BTreeMap::from([(slot, raft_addr)]),
        raft_key: RaftKey::from_hex(&"01".repeat(32)).unwrap(),
        storage: StorageOptions {
            name: SharedString::literal("test"),
            data_dir: SharedString::from(path.to_string_lossy()),
        },
        consensus: crate::raft_config(slot),
        durability: Durability::Stable,
        join: false,
        snapshot_entries: 8192,
    }
}

fn entry(command: KvCommand) -> KvEntry {
    KvEntry { at_ms: 0, command }
}

fn registered_client(state: &mut KvState) -> Result<u64> {
    match state.apply(entry(KvCommand::RegisterSession))? {
        KvApplyResult::RegisterSession(response) => Ok(response.client_id),
        KvApplyResult::Put(_) | KvApplyResult::Delete(_) | KvApplyResult::SetPeer => {
            bail!("session command returned the wrong result")
        }
    }
}

async fn registered_session(runtime: &RaftRuntime) -> Result<u64> {
    match runtime.propose(KvCommand::RegisterSession).await? {
        KvApplyResult::RegisterSession(response) => Ok(response.client_id),
        KvApplyResult::Put(_) | KvApplyResult::Delete(_) | KvApplyResult::SetPeer => {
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
    for _ in 0..100 {
        if runtime.mode().await == "leader" {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("single-node Raft runtime did not elect a leader")
}

async fn wait_for_cluster_leader(runtimes: &[Arc<RaftRuntime>], nodes: &[usize]) -> Result<usize> {
    for _ in 0..500 {
        let mut leader = None;
        for node in nodes {
            if runtimes[*node].mode().await == "leader" && leader.replace(*node).is_some() {
                leader = None;
                break;
            }
        }
        if let Some(leader) = leader {
            return Ok(leader);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("Raft cluster did not elect exactly one leader")
}

async fn wait_for_replicated_key(states: &[Arc<RwLock<KvState>>]) -> Result<()> {
    let name = KvName::new("test", "key")?;
    for _ in 0..200 {
        let mut present = true;
        for state in states {
            present &= state.read().await.entries.contains_key(&name);
        }
        if present {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("committed key did not reach every state machine")
}

async fn wait_for_leader(addr: SocketAddr) -> Result<()> {
    for _ in 0..100 {
        let (status, body) = post_json(addr, "Status", "{}")?;
        if status == 200 && body.contains("\"mode\":\"leader\"") {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("single-node Raft runtime did not elect a leader")
}

fn post_json(addr: SocketAddr, method: &str, body: &str) -> Result<(u16, String)> {
    let mut stream = std::net::TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let request = format!(
        "POST /basisdb.kv.v1.KvService/{method} HTTP/1.1\r\n\
         Host: {addr}\r\n\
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
