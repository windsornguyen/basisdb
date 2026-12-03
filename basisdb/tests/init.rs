//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Scenario: `bdb init` writes a three-node cluster, and each node starts
//! from its config alone, in a directory of its own, as each would on a
//! machine of its own. The hosts are 127.0.0.21 to 127.0.0.23, which Linux
//! routes to loopback, so every node serves on the same ports.
//!
//! Witnesses: the nodes elect a leader, the client token from tokens.toml
//! writes and reads a key, the admin token lists three voters, the secrets
//! directory is readable by its owner alone, and a second init into the same
//! directory is refused rather than overwriting the tokens.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tokio::time::sleep;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const HOSTS: [&str; 3] = ["127.0.0.21", "127.0.0.22", "127.0.0.23"];
const WAIT: Duration = Duration::from_millis(20);
const WAITS: u32 = 500;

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

fn bdb() -> Command {
    Command::new(env!("CARGO_BIN_EXE_bdb"))
}

fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn init(out: &Path, client_port: u16, raft_port: u16) -> Result<std::process::Output> {
    let mut command = bdb();
    command.args(["init", "--cluster", "init-test", "--data-dir", "data"]);
    command.args([
        "--client-port",
        &client_port.to_string(),
        "--raft-port",
        &raft_port.to_string(),
    ]);
    command.arg("--out").arg(out);
    for host in HOSTS {
        command.args(["--host", host]);
    }
    Ok(command.output()?)
}

#[tokio::test]
async fn invariant_init_writes_a_cluster_that_starts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let out = dir.path().join("cluster");
    let (client_port, raft_port) = (free_port()?, free_port()?);
    let written = init(&out, client_port, raft_port)?;
    assert!(written.status.success(), "{}", String::from_utf8_lossy(&written.stderr));
    let mode = fs_err::metadata(&out)?.permissions().mode() & 0o777;
    assert_eq!(0o700, mode, "the secrets directory is {mode:o}");
    let again = init(&out, client_port, raft_port)?;
    assert!(!again.status.success(), "a second init overwrote {}", out.display());

    let tokens: toml::Table = toml::from_str(&fs_err::read_to_string(out.join("tokens.toml"))?)?;
    let token = |name: &str| tokens[name].as_str().map(str::to_owned).ok_or("missing token");
    let (client, admin) = (token("client_token")?, token("admin_token")?);

    let mut nodes = Nodes(Vec::new());
    for id in 1..=HOSTS.len() {
        let home = dir.path().join(format!("machine-{id}"));
        fs_err::create_dir(&home)?;
        nodes.0.push(
            bdb()
                .args(["start", "--config"])
                .arg(out.join(format!("node-{id}.toml")))
                .current_dir(&home)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );
    }

    let cluster = Cluster { port: client_port, client: &client };
    let put = r#"{"success":[{"requestPut":{"key":"aW5pdA==","value":"b2s="}}]}"#;
    let committed = cluster.send("basisdb.kv.v1.KvService/Txn", &client, put).await?;
    assert!(committed.contains(r#""succeeded":true"#), "{committed}");
    let read =
        cluster.send("basisdb.kv.v1.KvService/Range", &client, r#"{"key":"aW5pdA=="}"#).await?;
    assert!(read.contains(r#""value":"b2s=""#), "{read}");
    let members = cluster.send("basisdb.admin.v1.AdminService/Membership", &admin, "{}").await?;
    for slot in 1..=3u64 {
        let voter = format!("\"{}\"", (slot << 32) | 1);
        assert!(members.contains(&voter), "voter {slot} missing from {members}");
    }
    Ok(())
}

/// The started cluster as a client sees it: the client port every node
/// serves, and the client token that finds the leader.
struct Cluster<'a> {
    port: u16,
    client: &'a str,
}

impl Cluster<'_> {
    /// Send one call to the leader, again to the next leader while leadership
    /// settles, and return the body of the reply that answered.
    async fn send(&self, path: &str, token: &str, body: &str) -> Result<String> {
        for _ in 0..WAITS {
            let leader = (wait_for_leader(self.port, self.client).await?, self.port);
            match post(leader, path, token, body) {
                Ok(reply) => return Ok(reply),
                Err(error) if moved(&error.to_string()) => sleep(WAIT).await,
                Err(error) => return Err(error),
            }
        }
        Err(format!("leadership never settled for {path}").into())
    }
}

/// Leadership moved between finding the leader and its answer.
fn moved(reply: &str) -> bool {
    reply.contains("leadership changed") || reply.contains("not leader")
}

/// The ready host whose node reports itself the leader.
async fn wait_for_leader(port: u16, token: &str) -> Result<&'static str> {
    for _ in 0..WAITS {
        for host in HOSTS {
            if !ready(host, port).unwrap_or(false) {
                continue;
            }
            let status = post((host, port), "basisdb.kv.v1.KvService/Status", token, "{}");
            if status.is_ok_and(|status| status.contains(r#""mode":"leader""#)) {
                return Ok(host);
            }
        }
        sleep(WAIT).await;
    }
    Err("no ready node became the leader".into())
}

fn ready(host: &str, port: u16) -> std::io::Result<bool> {
    let mut stream = TcpStream::connect((host, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    write!(stream, "GET /readyz HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n")?;
    let mut status = [0; b"HTTP/1.1 200 ".len()];
    stream.read_exact(&mut status)?;
    Ok(&status == b"HTTP/1.1 200 ")
}

/// One Connect call over a fresh HTTP/1.1 connection, returning the body of a 200.
fn post((host, port): (&str, u16), path: &str, token: &str, body: &str) -> Result<String> {
    let mut stream = TcpStream::connect((host, port))?;
    write!(
        stream,
        "POST /{path} HTTP/1.1\r\nHost: {host}:{port}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    match response.split_once("\r\n\r\n") {
        Some((head, body)) if head.starts_with("HTTP/1.1 200") => Ok(body.to_owned()),
        _ => Err(format!("{path} on {host} failed: {response}").into()),
    }
}
