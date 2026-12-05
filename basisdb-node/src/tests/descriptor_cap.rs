//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Property tests for the client descriptor cap (`listener::Capped`).

#![allow(clippy::needless_pass_by_value)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use axum::serve::Listener;
use basisdb_sql::kv::Memory;
use basisdb_sql::serve::Login;
use hegel::TestCase;
use hegel::generators as gs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};

use crate::listener::{Capped, Connection};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Model {
    rt: Runtime,
    cap: usize,
    addr: std::net::SocketAddr,
    /// Accepted server-side connections whose drop frees a descriptor slot synchronously.
    accepted: mpsc::UnboundedReceiver<Connection>,
    held_server: Vec<Connection>,
    held_clients: Vec<TcpStream>,
    stop: Arc<Notify>,
    accept_task: Option<tokio::task::JoinHandle<()>>,
}

impl Model {
    fn new(tc: &TestCase) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let cap = tc.draw(gs::integers::<usize>().min_value(1).max_value(8));
        let stop = Arc::new(Notify::new());
        let stop_loop = stop.clone();
        let (addr, accepted, accept_task) = rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("local_addr");
            let mut capped = Capped::new(listener, cap);
            let (tx, rx) = mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = stop_loop.notified() => break,
                        (conn, _) = capped.accept() => {
                            if tx.send(conn).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            (addr, rx, task)
        });
        Self {
            rt,
            cap,
            addr,
            accepted,
            held_server: Vec::new(),
            held_clients: Vec::new(),
            stop,
            accept_task: Some(accept_task),
        }
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        self.stop.notify_one();
        if let Some(task) = self.accept_task.take() {
            let _ = self.rt.block_on(async { tokio::time::timeout(TIMEOUT, task).await });
        }
    }
}

#[hegel::state_machine]
impl Model {
    /// Open one client connection. Below `cap` it is admitted, at `cap` it is closed immediately.
    #[rule(weight = 5.0)]
    fn connect(&mut self, _tc: TestCase) {
        let addr = self.addr;
        let full = self.held_server.len() == self.cap;
        if full {
            self.rt.block_on(async {
                let mut stream = TcpStream::connect(addr).await.expect("connect");
                let mut byte = [0_u8; 1];
                tokio::select! {
                    admitted = self.accepted.recv() => {
                        panic!("listener admitted connection past cap {} (open={})", self.cap, admitted.is_some());
                    }
                    read = tokio::time::timeout(TIMEOUT, stream.read(&mut byte)) => {
                        let read = read.expect("excess connection closes promptly");
                        assert!(
                            matches!(read, Ok(0) | Err(_)),
                            "connection past cap {} was admitted: {read:?}",
                            self.cap
                        );
                    }
                }
            });
            assert!(
                self.accepted.try_recv().is_err(),
                "listener yielded more than {} active connections",
                self.cap
            );
        } else {
            let (client, server) = self.rt.block_on(async {
                let client = TcpStream::connect(addr).await.expect("connect");
                let server = tokio::time::timeout(TIMEOUT, self.accepted.recv())
                    .await
                    .expect("slot below cap accepts promptly")
                    .expect("accept loop alive");
                (client, server)
            });
            self.held_clients.push(client);
            self.held_server.push(server);
            assert!(self.held_server.len() <= self.cap);
        }
    }

    /// Flood several excess connections while full, verifying none is admitted.
    #[rule(weight = 3.0)]
    fn flood_when_full(&mut self, tc: TestCase) {
        tc.assume(self.held_server.len() == self.cap);
        let burst = tc.draw(gs::integers::<usize>().min_value(1).max_value(6));
        let addr = self.addr;
        self.rt.block_on(async {
            let mut tasks = Vec::with_capacity(burst);
            for _ in 0..burst {
                tasks.push(tokio::spawn(async move {
                    let mut stream = TcpStream::connect(addr).await.expect("connect");
                    let mut byte = [0_u8; 1];
                    let read = tokio::time::timeout(TIMEOUT, stream.read(&mut byte))
                        .await
                        .expect("flood connection closes promptly");
                    assert!(
                        matches!(read, Ok(0) | Err(_)),
                        "flood connection past cap was served: {read:?}"
                    );
                }));
            }
            for task in tasks {
                task.await.expect("flood task");
            }
        });
        assert!(self.accepted.try_recv().is_err(), "flood exceeded cap {}", self.cap);
    }

    /// Close a drawn held connection, freeing its slot immediately for reuse.
    #[rule(weight = 4.0)]
    fn release(&mut self, tc: TestCase) {
        tc.assume(!self.held_server.is_empty());
        let idx =
            tc.draw(gs::integers::<usize>().min_value(0).max_value(self.held_server.len() - 1));
        self.held_server.swap_remove(idx);
        self.held_clients.swap_remove(idx);
    }
}

/// Invariant: `Capped` never admits more concurrent connections than its cap, closes every
/// connection past the cap on accept, and reuses freed slots immediately when connections
/// drop. Witness: Hegel drives `Capped` with caps 1..=8 through random connects, floods at
/// capacity, and releases, waiting only on accept and EOF events.
#[hegel::test(test_cases = 25)]
fn capped_listener_enforces_cap_and_reuses_slots(tc: TestCase) {
    let model = Model::new(&tc);
    hegel::stateful::machine(model).steps(40).run(tc);
}

/// Invariant: under `axum::serve`, held HTTP connections count against the cap, excess
/// connections are closed without reaching handlers, and releasing a held handler lets a
/// new request succeed once its connection closes. Witness: Hegel draws a cap 1..=6 and
/// excess count 1..=4, holds `cap` handlers on oneshot gates, verifies excess clients see
/// EOF, releases one gate, waits for its connection permit, and reads `"ok"` on a fresh
/// request.
#[hegel::test(test_cases = 15)]
fn capped_axum_serve_keeps_serving_after_flood(tc: TestCase) {
    let cap = tc.draw(gs::integers::<usize>().min_value(1).max_value(6));
    let excess = tc.draw(gs::integers::<usize>().min_value(1).max_value(4));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        let hold_mode = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let shutdown = Arc::new(Notify::new());
        let shutdown_signal = shutdown.clone();

        let app = Router::new().route(
            "/",
            get({
                let active = active.clone();
                let peak = peak.clone();
                let hold_mode = hold_mode.clone();
                let entered_tx = entered_tx.clone();
                move || async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    if hold_mode.load(Ordering::Acquire) {
                        let (tx, rx) = oneshot::channel();
                        let _ = entered_tx.send(tx);
                        let _ = rx.await;
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                    "ok"
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let capped = Capped::new(listener, cap);
        let slots = capped.slots();
        let server = tokio::spawn(async move {
            let _ = axum::serve(capped, app)
                .with_graceful_shutdown(async move {
                    shutdown_signal.notified().await;
                })
                .await;
        });

        let mut held_clients = Vec::with_capacity(cap);
        let mut releases = Vec::with_capacity(cap);
        for _ in 0..cap {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: node\r\nConnection: close\r\n\r\n")
                .await
                .expect("write");
            let release = tokio::time::timeout(TIMEOUT, entered_rx.recv())
                .await
                .expect("handler entered")
                .expect("channel open");
            held_clients.push(stream);
            releases.push(release);
        }

        for _ in 0..excess {
            let mut refused = TcpStream::connect(addr).await.expect("connect");
            let mut byte = [0_u8; 1];
            let read = tokio::time::timeout(TIMEOUT, refused.read(&mut byte))
                .await
                .expect("refused closes");
            assert!(matches!(read, Ok(0) | Err(_)), "excess connection served: {read:?}");
        }
        assert!(peak.load(Ordering::SeqCst) <= cap, "active handlers exceeded cap {cap}");

        // Release one held handler and verify that its full HTTP response arrives.
        hold_mode.store(false, Ordering::Release);
        let _ = releases.pop().expect("at least one").send(());
        let mut released = held_clients.pop().expect("at least one");
        let mut drained = String::new();
        tokio::time::timeout(TIMEOUT, released.read_to_string(&mut drained))
            .await
            .expect("released response finishes")
            .expect("read response");
        assert!(drained.ends_with("ok"));
        drop(released);

        // The client can see EOF before the server returns the permit.
        drop(
            tokio::time::timeout(TIMEOUT, slots.acquire())
                .await
                .expect("closed connection frees its slot")
                .expect("slots stay open"),
        );
        let mut fresh = TcpStream::connect(addr).await.expect("connect fresh");
        fresh
            .write_all(b"GET / HTTP/1.1\r\nHost: node\r\nConnection: close\r\n\r\n")
            .await
            .expect("write fresh");
        let mut reply = String::new();
        tokio::time::timeout(TIMEOUT, fresh.read_to_string(&mut reply))
            .await
            .expect("fresh request answered")
            .expect("read fresh");
        assert!(reply.ends_with("ok"), "freed slot did not serve: {reply:?}");

        for release in releases {
            let _ = release.send(());
        }
        drop(held_clients);
        drop(fresh);
        shutdown.notify_one();
        let _ = tokio::time::timeout(TIMEOUT, server).await;
    });
}

/// Invariant: SQL connections draw from the slots the HTTP listeners use, so
/// together they hold no more descriptors than the cap. Witness: with the one
/// slot held by an HTTP connection a SQL startup is closed unanswered, and once
/// that connection closes the next SQL startup is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_sql_connections_share_the_descriptor_cap() -> anyhow::Result<()> {
    let slots = Arc::new(Semaphore::new(1));
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http.local_addr()?;
    let mut capped = Capped::with_slots(http, slots.clone());
    let sql = TcpListener::bind("127.0.0.1:0").await?;
    let sql_addr = sql.local_addr()?;
    let db = Arc::new(Memory::new());
    let server = tokio::spawn(basisdb_sql::serve::serve(sql, slots, db, Login::Trust));

    let _client = TcpStream::connect(http_addr).await?;
    let (held, _) = tokio::time::timeout(TIMEOUT, capped.accept()).await?;
    let refused = sql_startup(sql_addr).await?;
    assert!(refused.is_empty(), "a SQL connection past the cap was answered: {refused:?}");

    drop(held);
    let answered = sql_startup(sql_addr).await?;
    assert_eq!(Some(&b'R'), answered.first(), "a freed slot did not serve SQL: {answered:?}");
    server.abort();
    Ok(())
}

/// Send a Postgres startup and return the first byte of the reply, or nothing
/// when the server closes the connection unanswered.
async fn sql_startup(addr: std::net::SocketAddr) -> anyhow::Result<Vec<u8>> {
    const PROTOCOL_3_0: u32 = 196_608;
    let parameters = b"user\0anyone\0\0";
    let mut startup = u32::try_from(8 + parameters.len())?.to_be_bytes().to_vec();
    startup.extend(PROTOCOL_3_0.to_be_bytes());
    startup.extend(parameters);
    let mut stream = TcpStream::connect(addr).await?;
    // A refused connection may be reset before the startup is written.
    if stream.write_all(&startup).await.is_err() {
        return Ok(Vec::new());
    }
    let mut reply = [0_u8; 1];
    match tokio::time::timeout(TIMEOUT, stream.read(&mut reply)).await? {
        Ok(read) => Ok(reply[..read].to_vec()),
        Err(_) => Ok(Vec::new()),
    }
}
