//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Scenario: a three-node cluster on 127.0.0.31 to 127.0.0.33 starts one node
//! at a time, as a supervisor brings machines up.
//!
//! Witnesses: alone, the first node cannot elect, so `/readyz` answers 503
//! naming the range with no leader. Once the others run, it answers 200.
//! `/metrics` refuses a call without the client token, and with it reports
//! the range's indexes and counts the proposal that a write made.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tokio::time::sleep;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const HOSTS: [&str; 3] = ["127.0.0.31", "127.0.0.32", "127.0.0.33"];
const WAIT: Duration = Duration::from_millis(20);
const WAITS: u32 = 500;
/// The example client token in docs/quickstart.md, and its digest below.
const CLIENT_TOKEN: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

/// Kills every node when the test ends, however it ends.
struct Nodes(Vec<Child>);

impl Drop for Nodes {
    fn drop(&mut self) {
        for node in &mut self.0 {
            let _ = node.kill();
            let _ = node.wait();
        }
    }
}

fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn config(id: usize, client_port: u16, raft_port: u16, data: &std::path::Path) -> String {
    let peers: Vec<String> = HOSTS
        .iter()
        .enumerate()
        .map(|(index, host)| {
            format!(
                r#"{{ id = {}, host = "{host}", client_port = {client_port}, raft_port = {raft_port} }}"#,
                index + 1
            )
        })
        .collect();
    format!(
        r#"[node]
id = {id}
host = "{host}"
client_port = {client_port}
raft_port = {raft_port}

[storage]
data_dir = "{data}"

[durability]
disk = "stable"

[cluster]
raft_key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
peers = [{peers}]

[auth]
mode = "token"
client_token_sha256 = "2a8abfa8cb9906290437854193ca6bca41d4d4e26d1d454bd66a35158095e737"
admin_token_sha256 = "8588cdfcd6d2b0d521bcf0bf5e7017c06a3f4a10a172d9af1436205e3af205ad"
"#,
        host = HOSTS[id - 1],
        data = data.display(),
        peers = peers.join(", "),
    )
}

fn start(dir: &std::path::Path, id: usize, client_port: u16, raft_port: u16) -> Result<Child> {
    let path = dir.join(format!("node-{id}.toml"));
    fs_err::write(&path, config(id, client_port, raft_port, &dir.join(format!("data-{id}"))))?;
    Ok(Command::new(env!("CARGO_BIN_EXE_bdb"))
        .args(["start", "--config"])
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?)
}

#[tokio::test]
async fn invariant_readyz_waits_for_a_leader_and_metrics_need_the_token() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (client_port, raft_port) = (free_port()?, free_port()?);
    let first = (HOSTS[0], client_port);
    let mut nodes = Nodes(vec![start(dir.path(), 1, client_port, raft_port)?]);

    // Alone, the node serves its API but can never elect.
    let (status, body) = wait_for(|| call(first, "GET", "/readyz", None, "")).await?;
    assert_eq!(503, status, "{body}");
    for reason in [
        "range directory is not ready",
        "range 0: no leader is known",
        "range 1: no leader is known",
    ] {
        assert!(body.lines().any(|line| line == reason), "{reason} missing from:\n{body}");
    }

    for id in 2..=3 {
        nodes.0.push(start(dir.path(), id, client_port, raft_port)?);
    }
    let mut waits = 0;
    while call(first, "GET", "/readyz", None, "")? != (200, "ready\n".to_owned()) {
        waits += 1;
        if waits > WAITS {
            return Err("the first node never became ready".into());
        }
        sleep(WAIT).await;
    }

    let leader = write(client_port).await?;

    assert_eq!(401, call(leader, "GET", "/metrics", None, "")?.0);
    let (status, metrics) = call(leader, "GET", "/metrics", Some(CLIENT_TOKEN), "")?;
    assert_eq!(200, status, "{metrics}");
    for series in [
        r#"basisdb_range_applied_index{range="1"}"#,
        r#"basisdb_range_commit_index{range="1"}"#,
        r#"basisdb_range_is_leader{range="1"} 1"#,
    ] {
        assert!(metrics.contains(series), "{series} missing from:\n{metrics}");
    }
    let proposals = metrics
        .lines()
        .find_map(|line| {
            line.strip_prefix(r#"basisdb_range_proposal_duration_seconds_count{range="1"} "#)
        })
        .ok_or("no proposal count for range 1")?;
    assert!(proposals.parse::<u64>()? >= 1, "the write's proposal was not counted");
    Ok(())
}

/// Write one key through the leader, again on the next leader while
/// leadership settles, and return the node that committed it.
async fn write(port: u16) -> Result<(&'static str, u16)> {
    let put = r#"{"success":[{"requestPut":{"key":"cHJvYmU=","value":"b2s="}}]}"#;
    for _ in 0..WAITS {
        let leader = wait_for_leader(port).await?;
        let (status, body) =
            call(leader, "POST", "/basisdb.kv.v1.KvService/Txn", Some(CLIENT_TOKEN), put)?;
        if status == 200 {
            return Ok(leader);
        }
        if !body.contains("leadership changed") && !body.contains("not leader") {
            return Err(format!("the write failed with {status}: {body}").into());
        }
        sleep(WAIT).await;
    }
    Err("leadership never settled for the write".into())
}

/// Retry `probe` until the node answers at all.
async fn wait_for<T>(probe: impl Fn() -> Result<T>) -> Result<T> {
    for _ in 0..WAITS {
        if let Ok(answer) = probe() {
            return Ok(answer);
        }
        sleep(WAIT).await;
    }
    Err("the node never answered".into())
}

async fn wait_for_leader(port: u16) -> Result<(&'static str, u16)> {
    for _ in 0..WAITS {
        for host in HOSTS {
            let status = call(
                (host, port),
                "POST",
                "/basisdb.kv.v1.KvService/Status",
                Some(CLIENT_TOKEN),
                "{}",
            );
            if status.is_ok_and(|(_, body)| body.contains(r#""mode":"leader""#)) {
                return Ok((host, port));
            }
        }
        sleep(WAIT).await;
    }
    Err("no node became the leader".into())
}

/// One request over a fresh HTTP/1.1 connection, returning its status and body.
fn call(
    (host, port): (&str, u16),
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> Result<(u16, String)> {
    let mut stream = TcpStream::connect((host, port))?;
    let authorization =
        token.map_or_else(String::new, |token| format!("Authorization: Bearer {token}\r\n"));
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\n{authorization}\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let (head, body) = response.split_once("\r\n\r\n").ok_or("no HTTP response")?;
    let status = head.split(' ').nth(1).ok_or("no status")?.parse()?;
    Ok((status, body.to_owned()))
}
