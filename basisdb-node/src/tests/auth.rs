//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Bearer tokens on the client API and the client token as the SQL password.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::net::TcpListener;

use super::{request_with, test_config, wait_for_runtime_leader};
use crate::range::Ranges;
use crate::service::{KvApi, kv_app};
use crate::token::{ClientAuth, TokenDigest};

const READER: &str = "events-reader";
const CLIENT: &str = "client-token";
const ADMIN: &str = "admin-token";
const STATUS: &str = "/basisdb.kv.v1.KvService/Status";
const MEMBERSHIP: &str = "/basisdb.admin.v1.AdminService/Membership";
const TABLES: &str = "/v1/tables";
const COUNT: &str = "/v1/tables/events/count";
const RANGE: &str = "/basisdb.kv.v1.KvService/Range";
const WATCH: &str = "/basisdb.kv.v1.KvService/Watch";

/// Scenario: a node requires tokens. Witness: each route answers only its
/// own token, a missing token is `unauthenticated` (401), any other token is
/// `permission_denied` (403), and the health probe needs none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_each_route_accepts_only_its_token() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (http, _sql, tasks) = serve(dir.path()).await?;

    let cases: [(&str, Option<&str>, u16, &str); 14] = [
        (STATUS, None, 401, "\"code\":\"unauthenticated\""),
        (STATUS, Some("wrong"), 403, "\"code\":\"permission_denied\""),
        (STATUS, Some(ADMIN), 403, "\"code\":\"permission_denied\""),
        (STATUS, Some(CLIENT), 200, "\"mode\""),
        (RANGE, None, 401, "\"code\":\"unauthenticated\""),
        // Past the token check, the empty request reaches Range itself.
        (RANGE, Some(CLIENT), 400, "key must not be empty"),
        (MEMBERSHIP, None, 401, "\"code\":\"unauthenticated\""),
        (MEMBERSHIP, Some(CLIENT), 403, "\"code\":\"permission_denied\""),
        (MEMBERSHIP, Some(ADMIN), 200, "\"voters\""),
        (TABLES, None, 401, "A bearer token is required."),
        (TABLES, Some(ADMIN), 403, "The bearer token does not grant this route."),
        (TABLES, Some(CLIENT), 200, "[]"),
        (COUNT, None, 401, "A bearer token is required."),
        (COUNT, Some(ADMIN), 403, "The bearer token does not grant this route."),
    ];
    for (path, token, status, body) in cases {
        let headers = token.map_or(String::new(), bearer);
        let method = if matches!(path, TABLES | COUNT) { "GET" } else { "POST" };
        let (got, text) = request_with(http, method, path, &headers, "{}")?;
        assert_eq!((status, true), (got, text.contains(body)), "{path} with {token:?}: {text}");
    }
    let (status, _) = request_with(http, "GET", COUNT, &bearer(CLIENT), "")?;
    assert!(![401, 403].contains(&status), "the client token reaches the table routes");
    assert_eq!(200, request_with(http, "GET", "/healthz", "", "")?.0);

    for task in tasks {
        task.abort();
    }
    Ok(())
}

/// A reader can inspect only its named table, including when a client creates it after startup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_reader_token_grants_one_table_read() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (http, sql, tasks) = serve(dir.path()).await?;
    let call = |method, path, token, body| request_with(http, method, path, &bearer(token), body);
    let (status, body) = call("POST", "/basisdb.kv.v1.KvService/RegisterSession", CLIENT, "{}")?;
    assert_eq!(200, status, "{body}");
    let session: serde_json::Value = serde_json::from_str(&body)?;
    let Some(id) = session["clientId"].as_str() else { bail!("session has no ID") };
    let path = format!("/v1/tables/events/ingest?client_id={id}&sequence=1");
    let (status, body) = call("POST", &path, CLIENT, r#"{"id":1}"#)?;
    assert_eq!(200, status, "{body}");
    let (status, body) = call("GET", "/v1/tables/events/rows", READER, "")?;
    assert_eq!(200, status, "{body}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body)?,
        serde_json::json!({"columns":["data"],"rows":[[r#"{"id":1}"#]]})
    );
    for (method, path) in [
        ("GET", "/v1/tables/other/rows"),
        ("GET", TABLES),
        ("GET", COUNT),
        ("POST", &path),
        ("POST", RANGE),
        ("POST", MEMBERSHIP),
    ] {
        assert_eq!(403, call(method, path, READER, "")?.0, "{method} {path}");
    }
    let denied = tokio::task::spawn_blocking(move || login(sql, READER)).await??;
    assert!(contains(&denied, b"C28P01"));
    for task in tasks {
        task.abort();
    }
    Ok(())
}

/// Scenario: a client opens the server-streaming `Watch`. Witness: the
/// stream opens only for the client token, and the refusals arrive before
/// any stream does, as 401 and 403.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_watch_opens_only_for_the_client_token() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (http, _sql, tasks) = serve(dir.path()).await?;
    let open = move || -> Result<_> {
        Ok([
            open_watch(http, None)?,
            open_watch(http, Some(ADMIN))?,
            open_watch(http, Some(CLIENT))?,
        ])
    };
    let [missing, admin, client] = tokio::task::spawn_blocking(open).await??;

    assert_eq!(401, missing.0, "{}", missing.1);
    assert_eq!(403, admin.0, "{}", admin.1);
    assert_eq!(200, client.0, "{}", client.1);
    assert!(client.1.to_ascii_lowercase().contains("application/connect+json"), "{}", client.1);

    for task in tasks {
        task.abort();
    }
    Ok(())
}

/// Open a Connect JSON Watch on every key and return the status and response
/// head, without waiting for a stream that stays open.
fn open_watch(addr: SocketAddr, token: Option<&str>) -> Result<(u16, String)> {
    let mut stream = std::net::TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let message = br#"{"key":"AA==","rangeEnd":"AA=="}"#;
    let mut body = vec![0];
    body.extend(frame_len(message.len())?);
    body.extend(message);
    let request = format!(
        "POST {WATCH} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         {}\
         Content-Type: application/connect+json\r\n\
         Connect-Protocol-Version: 1\r\n\
         Content-Length: {}\r\n\
         \r\n",
        token.map_or(String::new(), bearer),
        body.len()
    );
    stream.write_all(request.as_bytes())?;
    stream.write_all(&body)?;
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    let head = String::from_utf8(head)?;
    let Some(status) = head.split_whitespace().nth(1) else {
        bail!("HTTP response missing status: {head}");
    };
    Ok((status.parse()?, head))
}

/// Scenario: SQL clients log in with a cleartext password under any user
/// name. Witness: the client token is accepted and anything else is refused
/// with SQLSTATE 28P01.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_sql_password_is_the_client_token() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (_http, sql, tasks) = serve(dir.path()).await?;
    let logins = move || -> Result<_> { Ok((login(sql, CLIENT)?, login(sql, ADMIN)?)) };
    let (accepted, refused) = tokio::task::spawn_blocking(logins).await??;

    assert_eq!(AUTHENTICATION_OK, accepted.get(..9).unwrap_or_default());
    assert!(contains(&refused, b"C28P01"), "refusal: {refused:?}");

    for task in tasks {
        task.abort();
    }
    Ok(())
}

/// `R`, length 8, code 0.
const AUTHENTICATION_OK: &[u8] = &[b'R', 0, 0, 0, 8, 0, 0, 0, 0];
/// `R`, length 8, code 3.
const CLEARTEXT_PASSWORD: &[u8] = &[b'R', 0, 0, 0, 8, 0, 0, 0, 3];
const PROTOCOL_3_0: u32 = 196_608;

/// Start up as user `anyone`, answer the password request with `password`,
/// and return what the server sends next.
fn login(addr: SocketAddr, password: &str) -> Result<Vec<u8>> {
    let mut stream = std::net::TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let parameters = b"user\0anyone\0\0";
    let mut startup = frame_len(4 + 4 + parameters.len())?.to_vec();
    startup.extend(PROTOCOL_3_0.to_be_bytes());
    startup.extend(parameters);
    stream.write_all(&startup)?;
    let mut request = [0; 9];
    stream.read_exact(&mut request)?;
    if request != CLEARTEXT_PASSWORD {
        bail!("server did not ask for a cleartext password: {request:?}");
    }
    let mut message = vec![b'p'];
    message.extend(frame_len(4 + password.len() + 1)?);
    message.extend(password.as_bytes());
    message.push(0);
    stream.write_all(&message)?;
    let mut reply = vec![0; 512];
    let read = stream.read(&mut reply)?;
    reply.truncate(read);
    Ok(reply)
}

fn frame_len(len: usize) -> Result<[u8; 4]> {
    Ok(u32::try_from(len)?.to_be_bytes())
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

fn bearer(token: &str) -> String {
    format!("Authorization: Bearer {token}\r\n")
}

/// A single node requiring tokens, serving the client API and SQL.
async fn serve(
    dir: &std::path::Path,
) -> Result<(SocketAddr, SocketAddr, Vec<tokio::task::JoinHandle<()>>)> {
    let mut config = test_config(dir);
    config.auth = ClientAuth::Token {
        client: TokenDigest::of(CLIENT.as_bytes()),
        admin: TokenDigest::of(ADMIN.as_bytes()),
        readers: [("events".to_owned(), TokenDigest::of(READER.as_bytes()))].into(),
    };
    let (ranges, runtime, _) = Ranges::open_first(&config).await?;
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;
    let api = Arc::new(KvApi::new(ranges.clone()));
    let http = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    let sql = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    let addrs = (http.local_addr()?, sql.local_addr()?);
    let login = config.auth.sql_login();
    let app = kv_app(api.clone());
    let tasks = vec![
        tokio::spawn(async move { drop(driver.await) }),
        tokio::spawn(async move { drop(axum::serve(http, app).await) }),
        tokio::spawn(async move { drop(basisdb_sql::serve::serve(sql, api, login).await) }),
    ];
    Ok((addrs.0, addrs.1, tasks))
}
