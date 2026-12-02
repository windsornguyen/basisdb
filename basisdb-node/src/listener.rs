//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Client connections hold at most the descriptors storage does not need, so
//! a flood of clients is refused at accept and never leaves the WAL or a
//! snapshot unable to open a file.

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

/// Descriptors kept for every range's WAL, snapshots, segments and peer streams,
/// or half the limit when the limit is small.
const STORAGE_DESCRIPTORS: u64 = 1024;

#[derive(Debug, Error)]
#[error(
    "The open-file limit is {limit}, which leaves no descriptors for clients after those kept for storage. Raise it with `ulimit -n`."
)]
pub(crate) struct NoClientDescriptors {
    limit: u64,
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

/// How many client connections the node accepts at once.
pub(crate) fn client_connections() -> Result<usize, NoClientDescriptors> {
    raise_limit();
    let limit = getrlimit(Resource::Nofile).current.unwrap_or(u64::MAX);
    let clients = limit.saturating_sub(STORAGE_DESCRIPTORS.min(limit / 2));
    if clients == 0 {
        return Err(NoClientDescriptors { limit });
    }
    Ok(usize::try_from(clients).unwrap_or(usize::MAX).min(Semaphore::MAX_PERMITS))
}

/// A listener that closes each connection past `connections` as it is accepted.
pub(crate) struct Capped {
    inner: TcpListener,
    slots: Arc<Semaphore>,
}

impl Capped {
    #[cfg(test)]
    pub(crate) fn new(inner: TcpListener, connections: usize) -> Self {
        Self::with_slots(inner, Arc::new(Semaphore::new(connections)))
    }

    pub(crate) fn with_slots(inner: TcpListener, slots: Arc<Semaphore>) -> Self {
        Self { inner, slots }
    }

    /// The connection slots, for a test to learn when a closed connection frees one.
    #[cfg(test)]
    pub(crate) fn slots(&self) -> Arc<Semaphore> {
        self.slots.clone()
    }
}

impl axum::serve::Listener for Capped {
    type Io = Connection;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, addr) = axum::serve::Listener::accept(&mut self.inner).await;
            if let Ok(slot) = self.slots.clone().try_acquire_owned() {
                return (Connection { stream, _slot: slot }, addr);
            }
            debug!(%addr, "refused a client connection past the descriptor cap");
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// An accepted stream that frees its slot when it closes.
pub(crate) struct Connection {
    stream: TcpStream,
    _slot: OwnedSemaphorePermit,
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
