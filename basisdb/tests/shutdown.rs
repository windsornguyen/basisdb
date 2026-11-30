//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Scenario: a running `bdb start` receives SIGTERM, as a Dedalus Machine
//! sends before it sleeps. Witness: the process exits on its own, with
//! status 0, after logging its clean shutdown. A node that never exits never
//! records the proof its next boot resumes from.

use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::Duration;

use tokio::time::sleep;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// How long the node may take to serve, and then to exit after SIGTERM.
const WAIT: Duration = Duration::from_millis(20);
const WAITS: u32 = 500;

fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

#[tokio::test]
async fn invariant_sigterm_stops_the_node() -> Result<()> {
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
mode = "none"
"#
        ),
    )?;
    let mut node = Command::new(env!("CARGO_BIN_EXE_bdb"))
        .args(["start", "--config"])
        .arg(&config)
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;

    let mut waits = 0;
    while TcpStream::connect(("127.0.0.1", client_port)).is_err() {
        waits += 1;
        if waits > WAITS {
            node.kill()?;
            return Err("the node never served its client API".into());
        }
        sleep(WAIT).await;
    }
    let signalled = Command::new("kill").args(["-TERM", &node.id().to_string()]).status()?;
    assert!(signalled.success(), "kill -TERM failed: {signalled}");

    let mut waits = 0;
    let status = loop {
        if let Some(status) = node.try_wait()? {
            break status;
        }
        waits += 1;
        if waits > WAITS {
            node.kill()?;
            return Err(format!("bdb was still running {:?} after SIGTERM", WAIT * WAITS).into());
        }
        sleep(WAIT).await;
    };
    let mut log = String::new();
    if let Some(mut stdout) = node.stdout.take() {
        stdout.read_to_string(&mut log)?;
    }
    if let Some(mut stderr) = node.stderr.take() {
        stderr.read_to_string(&mut log)?;
    }
    assert!(status.success(), "bdb exited with {status}:\n{log}");
    assert!(log.contains("recorded a clean shutdown"), "no clean shutdown in the log:\n{log}");
    Ok(())
}
