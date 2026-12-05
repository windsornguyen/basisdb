//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Client connections hold at most the descriptors storage and peers do not
//! need, so a flood of clients is refused at accept and never leaves the WAL
//! or a snapshot unable to open a file, or a peer unable to connect.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rustix::process::{Resource, getrlimit};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::debug;

use crate::transport::MESSAGE_STREAMS;

/// Descriptors kept for every range's WAL, snapshots, segments and peer streams,
/// or half the limit when the limit is small.
const STORAGE_DESCRIPTORS: u64 = 1024;

#[derive(Debug, Error)]
#[error(
    "The open-file limit is {limit}, which leaves no descriptors for clients after those kept for storage and {peers} peer connections. Raise it with `ulimit -n`."
)]
pub(crate) struct NoClientDescriptors {
    limit: u64,
    peers: usize,
}

/// Raise the soft open-file limit to the hard one, as far as the platform allows.
#[cfg(target_os = "linux")]
fn raise_limit() {
    let limit = getrlimit(Resource::Nofile);
    let raised = rustix::process::Rlimit { current: limit.maximum, maximum: limit.maximum };
    if let Err(error) = rustix::process::setrlimit(Resource::Nofile, raised) {
        debug!(%error, "the open-file limit stays at its soft value");
    }
}

/// macOS refuses a soft limit above its per-process maximum, so the limit stays as set.
#[cfg(not(target_os = "linux"))]
fn raise_limit() {}

/// The inbound connections `members` may hold on a node at once: each one's
/// message streams and a snapshot transfer per range, twice over, since a
/// member that reconnects dials before the node sees the old connection close.
pub(crate) fn peer_connections(members: usize, ranges: usize) -> usize {
    members.saturating_mul(MESSAGE_STREAMS + ranges).saturating_mul(2)
}

/// The connection slots of both listeners under the process's open-file limit,
/// keeping `peers` of them from clients.
pub(crate) fn connection_slots(peers: usize) -> Result<Slots, NoClientDescriptors> {
    raise_limit();
    Slots::within(getrlimit(Resource::Nofile).current.unwrap_or(u64::MAX), peers)
}

/// The connections the client and peer listeners may hold, out of one budget.
pub(crate) struct Slots {
    /// Every connection on either listener holds one, so together they stay within the budget.
    pub(crate) all: Arc<Semaphore>,
    /// Client connections also hold one of these, which number `peers` fewer
    /// than the budget, so peers can always connect however many clients do.
    pub(crate) clients: Arc<Semaphore>,
}

impl Slots {
    /// Split the descriptors storage does not need under an open-file `limit`.
    pub(crate) fn within(limit: u64, peers: usize) -> Result<Self, NoClientDescriptors> {
        let budget = limit.saturating_sub(STORAGE_DESCRIPTORS.min(limit / 2));
        let clients = budget.saturating_sub(u64::try_from(peers).unwrap_or(u64::MAX));
        if clients == 0 {
            return Err(NoClientDescriptors { limit, peers });
        }
        Ok(Self {
            all: Arc::new(Semaphore::new(permits(budget))),
            clients: Arc::new(Semaphore::new(permits(clients))),
        })
    }

    /// The client listener, capped by both the client slots and the budget.
    pub(crate) fn clients(&self, inner: TcpListener) -> Capped {
        Capped::with_slots(inner, vec![self.clients.clone(), self.all.clone()])
    }

    /// The peer listener, capped by the budget alone.
    pub(crate) fn peers(&self, inner: TcpListener) -> Capped {
        Capped::with_slots(inner, vec![self.all.clone()])
    }
}

fn permits(count: u64) -> usize {
    usize::try_from(count).unwrap_or(usize::MAX).min(Semaphore::MAX_PERMITS)
}

/// A listener that closes each connection it cannot take a slot from every semaphore for.
pub(crate) struct Capped {
    inner: TcpListener,
    slots: Vec<Arc<Semaphore>>,
}

impl Capped {
    #[cfg(test)]
    pub(crate) fn new(inner: TcpListener, connections: usize) -> Self {
        Self::with_slots(inner, vec![Arc::new(Semaphore::new(connections))])
    }

    fn with_slots(inner: TcpListener, slots: Vec<Arc<Semaphore>>) -> Self {
        Self { inner, slots }
    }

    /// The connection slots of a listener built by `new`, for a test to learn
    /// when a closed connection frees one.
    #[cfg(test)]
    pub(crate) fn slots(&self) -> Arc<Semaphore> {
        self.slots[0].clone()
    }
}

impl axum::serve::Listener for Capped {
    type Io = Connection;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, addr) = axum::serve::Listener::accept(&mut self.inner).await;
            let slots = self.slots.iter().map(|slots| slots.clone().try_acquire_owned().ok());
            if let Some(slots) = slots.collect() {
                return (Connection { stream, _slots: slots }, addr);
            }
            debug!(%addr, "refused a connection past the descriptor cap");
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// An accepted stream that frees its slots when it closes.
pub(crate) struct Connection {
    stream: TcpStream,
    _slots: Vec<OwnedSemaphorePermit>,
}

impl AsyncRead for Connection {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}
