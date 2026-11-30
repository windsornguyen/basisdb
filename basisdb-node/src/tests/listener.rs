//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::routing::get;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::listener::Capped;

const SLOTS: usize = 2;

async fn answers(addr: std::net::SocketAddr) -> Result<String> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(b"GET / HTTP/1.1\r\nHost: node\r\nConnection: close\r\n\r\n").await?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await?;
    Ok(reply)
}

/// The invariant: client connections never take more descriptors than the
/// cap, and the node keeps serving past it. The witness is a listener with
/// two slots: two held connections fill it, a third is closed as soon as it
/// is accepted, and once one held connection closes, a new request is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_connections_past_the_cap_are_refused_not_fatal() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let app = Router::new().route("/", get(|| async { "ok" }));
    tokio::spawn(async move { axum::serve(Capped::new(listener, SLOTS), app).await });

    let mut held = Vec::new();
    for _ in 0..SLOTS {
        let mut stream = TcpStream::connect(addr).await?;
        stream.write_all(b"GET / HTTP/1.1\r\nHost: node\r\n\r\n").await?;
        let mut first = [0; 12];
        stream.read_exact(&mut first).await?;
        held.push(stream);
    }
    let mut refused = TcpStream::connect(addr).await?;
    let mut byte = [0; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), refused.read(&mut byte)).await?;
    assert!(matches!(read, Ok(0) | Err(_)), "a connection past the cap was served: {read:?}");

    drop(held.pop());
    let mut served = String::new();
    for _ in 0..100 {
        served = answers(addr).await.unwrap_or_default();
        if served.ends_with("ok") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(served.ends_with("ok"), "a freed slot was not reused: {served:?}");
    Ok(())
}
