//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Bound concurrent handshakes before any HTTP request reaches a router.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::serve::Listener;
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_util::either::Either;

type Io<T> = Either<T, Box<TlsStream<T>>>;

const MAX_HANDSHAKES: usize = 128;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

type Handshake<L> =
    BoxFuture<'static, io::Result<(Io<<L as Listener>::Io>, <L as Listener>::Addr)>>;

pub(crate) struct Secure<L: Listener> {
    inner: L,
    acceptor: Option<TlsAcceptor>,
    pending: FuturesUnordered<Handshake<L>>,
}

impl<L: Listener> Secure<L> {
    pub(crate) fn new(inner: L, tls: Option<Arc<rustls::ServerConfig>>) -> Self {
        Self { inner, acceptor: tls.map(TlsAcceptor::from), pending: FuturesUnordered::new() }
    }
}

impl<L> Listener for Secure<L>
where
    L: Listener,
    L::Addr: Send + 'static,
{
    type Io = Io<L::Io>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let Some(acceptor) = &self.acceptor else {
            let (stream, addr) = self.inner.accept().await;
            return (Either::Left(stream), addr);
        };
        loop {
            tokio::select! {
                Some(result) = self.pending.next(), if !self.pending.is_empty() => {
                    match result {
                        Ok(accepted) => return accepted,
                        Err(error) => tracing::debug!(%error, "refused TLS connection"),
                    }
                }
                (stream, addr) = self.inner.accept(), if self.pending.len() < MAX_HANDSHAKES => {
                    let acceptor = acceptor.clone();
                    self.pending.push(Box::pin(async move {
                        let stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream))
                            .await
                            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out"))??;
                        Ok((Either::Right(Box::new(stream)), addr))
                    }));
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}
