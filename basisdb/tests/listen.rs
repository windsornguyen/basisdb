//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Scenario: a node advertises `host = "127.0.0.1"` but binds
//! `listen = "0.0.0.0"`, as a Dedalus Machine advertises its Mesh IP while
//! serving on every interface. Witness: the node answers at 127.0.0.2, an
//! address only the wildcard bind covers, while Status still names the
//! advertised address. Linux routes all of 127.0.0.0/8 to loopback.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tokio::time::sleep;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const WAIT: Duration = Duration::from_millis(20);
const WAITS: u32 = 500;
/// The example client token in docs/quickstart.md, and its digest below.
const CLIENT_TOKEN: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// Kills the node when the test ends, however it ends.
struct Node(Child);

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn invariant_listen_binds_apart_from_the_advertised_host() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (client_port, raft_port) = (free_port()?, free_port()?);
    let config = dir.path().join("node.toml");
    let data = dir.path().join("data");
    fs_err::write(
        &config,
        format!(
            r#"[node]
id = 1
host = "127.0.0.1"
listen = "0.0.0.0"
client_port = {client_port}
raft_port = {raft_port}

[storage]
data_dir = {data:?}

[durability]
disk = "stable"

[cluster]
raft_key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
peers = [{{ id = 1, host = "127.0.0.1", client_port = {client_port}, raft_port = {raft_port} }}]

[auth]
mode = "token"
client_token_sha256 = "2a8abfa8cb9906290437854193ca6bca41d4d4e26d1d454bd66a35158095e737"
admin_token_sha256 = "8588cdfcd6d2b0d521bcf0bf5e7017c06a3f4a10a172d9af1436205e3af205ad"
"#
        ),
    )?;
    let _node = Node(
        Command::new(env!("CARGO_BIN_EXE_bdb"))
            .args(["start", "--config"])
            .arg(&config)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );

    let mut waits = 0;
    let status = loop {
        if let Ok(status) = post(("127.0.0.2", client_port), "Status", "{}") {
            break status;
        }
        waits += 1;
        if waits > WAITS {
            return Err("the node never answered at 127.0.0.2".into());
        }
        sleep(WAIT).await;
    };
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    assert!(status.contains(r#""nodeId":"4294967297""#), "{status}");
    Ok(())
}

/// One Connect call over a fresh HTTP/1.1 connection, returning the raw response.
fn post(addr: (&str, u16), method: &str, body: &str) -> Result<String> {
    let mut stream = TcpStream::connect(addr)?;
    write!(
        stream,
        "POST /basisdb.kv.v1.KvService/{method} HTTP/1.1\r\nHost: {}:{}\r\n\
         Authorization: Bearer {CLIENT_TOKEN}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        addr.0,
        addr.1,
        body.len()
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response)
}
