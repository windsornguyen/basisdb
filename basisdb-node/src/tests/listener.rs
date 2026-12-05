//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::future::IntoFuture;
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::routing::get;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::listener::{Capped, Slots};

const SLOTS: usize = 2;
/// An open-file limit small enough that a test fills every client slot.
const LIMIT: u64 = 16;
const PEER_CONNECTIONS: usize = 2;
const TIMEOUT: Duration = Duration::from_secs(5);

/// A connection holding a slot after one answered request, or `None` when the listener closed it.
async fn hold(addr: std::net::SocketAddr) -> Result<Option<TcpStream>> {
    let mut stream = TcpStream::connect(addr).await?;
    if stream.write_all(b"GET / HTTP/1.1\r\nHost: node\r\n\r\n").await.is_err() {
        return Ok(None);
    }
    let mut status = [0; 12];
    let read = tokio::time::timeout(TIMEOUT, stream.read_exact(&mut status)).await?;
    Ok(read.is_ok().then_some(stream))
}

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
    let capped = Capped::new(listener, SLOTS);
    let slots = capped.slots();
    tokio::spawn(async move { axum::serve(capped, app).await });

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
    drop(tokio::time::timeout(Duration::from_secs(5), slots.acquire()).await??);
    let served = answers(addr).await?;
    assert!(served.ends_with("ok"), "a freed slot was not reused: {served:?}");
    Ok(())
}

/// The invariant: clients never hold the connections peers need, so no number
/// of clients stops replication. The witness builds both listeners from one
/// small limit as the node does, holds client connections until the client
/// listener closes one, and a request to the peer listener is still served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_clients_never_take_peer_slots() -> Result<()> {
    let slots = Slots::within(LIMIT, PEER_CONNECTIONS)?;
    let clients = TcpListener::bind("127.0.0.1:0").await?;
    let peers = TcpListener::bind("127.0.0.1:0").await?;
    let (client_addr, peer_addr) = (clients.local_addr()?, peers.local_addr()?);
    let app = Router::new().route("/", get(|| async { "ok" }));
    tokio::spawn(axum::serve(slots.clients(clients), app.clone()).into_future());
    tokio::spawn(axum::serve(slots.peers(peers), app).into_future());

    let mut held = Vec::new();
    while let Some(stream) = hold(client_addr).await? {
        held.push(stream);
        assert!(held.len() <= usize::try_from(LIMIT)?, "clients passed the open-file limit");
    }
    let served = answers(peer_addr).await.unwrap_or_else(|error| error.to_string());
    assert!(
        served.ends_with("ok"),
        "a peer was refused while {} clients held their slots: {served:?}",
        held.len()
    );
    Ok(())
}

/// The invariant: a node whose limit leaves no client slot beside the peer
/// reserve refuses to start rather than serve without one.
#[test]
fn invariant_no_client_slot_refuses_start() -> Result<()> {
    assert!(Slots::within(LIMIT, usize::try_from(LIMIT)?).is_err());
    Ok(())
}
