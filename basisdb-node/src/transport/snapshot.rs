//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Snapshot transfer (dissertation chapter 5). The first chunk's header is
//! one JSON line naming the range, the sender, its advertised Raft address and
//! its term. The chunks' data are the
//! bytes of the leader's `snapshot/current`, so the receiver installs exactly
//! the file that was sent. The first chunk carries the signature over its
//! header, and the last chunk carries the signature over the header and data.

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use basisdb_proto::generated::basisdb::raft::v1::{SnapshotChunk, SnapshotChunkView};
use connectrpc::{ConnectError, ErrorCode, InboundStream};
use dedalus_raft::raft::{InstallSnapshotRequest, Message, Payload};
use dedalus_raft::{NodeId, SnapshotOutcome, Term};
use fs_err::tokio::File;
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::{Duration, timeout};
use tracing::{info, warn};

use super::{PeerTransport, client};
use crate::RaftKey;
use crate::auth::RaftSigner;
use crate::range::{RangeId, Ranges};
use crate::snapshot;

/// A transfer has no overall deadline, since a large snapshot may take minutes. Only a stall fails it.
const SNAPSHOT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ENVELOPE_BYTES: usize = 1024;
const READ_CHUNK_BYTES: usize = 64 * 1024;
/// The largest chunk: a header, a full read or a signature, and protobuf framing.
pub(super) const MAX_CHUNK_BYTES: usize = READ_CHUNK_BYTES + MAX_ENVELOPE_BYTES;

type InboundChunk = connectrpc::StreamMessage<SnapshotChunk>;

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    range: RangeId,
    from: NodeId,
    /// Where the receiver replies while it has no route to the sender's slot.
    raft_addr: SocketAddr,
    term: Term,
}

#[derive(Debug, Error)]
enum IncomingError {
    #[error("snapshot stream could not be read")]
    Stream(#[source] ConnectError),
    #[error("snapshot file I/O failed")]
    Io(#[from] io::Error),
    #[error("snapshot body exceeds {MAX_SNAPSHOT_BYTES} bytes")]
    TooLarge,
    #[error("snapshot header line exceeds {MAX_ENVELOPE_BYTES} bytes")]
    EnvelopeTooLarge,
    #[error("snapshot stream does not open with a header line")]
    MissingEnvelope,
    #[error("snapshot header line is not a range, sender, Raft address and term")]
    InvalidEnvelope(#[source] serde_json::Error),
    #[error("snapshot is for range {range}, which this node does not host")]
    UnknownRange { range: RangeId },
    #[error("snapshot stream carries a chunk out of order")]
    Misordered,
    #[error("invalid Raft signature")]
    InvalidSignature,
    #[error("Raft key could not start a signature")]
    Signer,
}

impl From<IncomingError> for ConnectError {
    fn from(error: IncomingError) -> Self {
        let code = match &error {
            IncomingError::Io(_) | IncomingError::Signer => ErrorCode::Internal,
            IncomingError::InvalidSignature => ErrorCode::Unauthenticated,
            IncomingError::TooLarge => ErrorCode::ResourceExhausted,
            IncomingError::Stream(_)
            | IncomingError::EnvelopeTooLarge
            | IncomingError::MissingEnvelope
            | IncomingError::InvalidEnvelope(_)
            | IncomingError::Misordered => ErrorCode::InvalidArgument,
            IncomingError::UnknownRange { .. } => ErrorCode::NotFound,
        };
        Self::new(code, format!("{:#}", anyhow::Error::new(error)))
    }
}

impl PeerTransport {
    /// Stream the snapshot file at `path` to `to` without waiting, then report how it ended.
    pub(crate) fn send_snapshot(
        self: &Arc<Self>,
        range: RangeId,
        to: NodeId,
        from: NodeId,
        term: Term,
        path: PathBuf,
        gc: Option<crate::runtime::snapshot_gc::SnapshotGc>,
    ) {
        let Some(addr) = self.address(to) else {
            warn!(to = to.0, "failed to send Raft snapshot to a node with no known address");
            self.report(range, (to, SnapshotOutcome::Failed));
            return;
        };
        let transport = self.clone();
        tokio::spawn(async move {
            let hold = match crate::runtime::snapshot_gc::SnapshotGc::acquire(gc).await {
                Ok(hold) => hold,
                Err(error) => {
                    warn!(%error, "could not protect snapshot transfer");
                    transport.report(range, (to, SnapshotOutcome::Failed));
                    return;
                }
            };
            let (key, delay) = (&transport.key, transport.snapshot_chunk_delay);
            let envelope = Envelope { range, from, raft_addr: transport.raft_addr, term };
            let outcome = match post_snapshot(
                addr,
                key,
                &envelope,
                &path,
                delay,
                transport.tls.clone(),
            )
            .await
            {
                Ok(()) => {
                    info!(to = to.0, "sent Raft snapshot");
                    SnapshotOutcome::Delivered
                }
                Err(error) => {
                    warn!(error = %format!("{error:#}"), to = to.0, "failed to send Raft snapshot");
                    SnapshotOutcome::Failed
                }
            };
            transport.report(range, (to, outcome));
            drop(hold);
        });
    }
}

/// Each transfer dials its own connection, so it never queues behind the message stream.
async fn post_snapshot(
    addr: SocketAddr,
    key: &RaftKey,
    envelope: &Envelope,
    path: &Path,
    delay: Duration,
    tls: Option<std::sync::Arc<rustls::ClientConfig>>,
) -> Result<()> {
    let mut header = serde_json::to_vec(envelope).context("encoding snapshot header")?;
    header.push(b'\n');
    let mut file = File::open(path).await.context("opening snapshot")?;
    let mut signer = key.signer().context("signing Raft snapshot")?;
    let (chunks, mut body) = mpsc::channel(1);
    let upload = async move {
        signer.update(&header);
        // The header's own signature lets the receiver refuse a stranger before it writes.
        let opening = signer.clone().finish();
        offer(&chunks, SnapshotChunk { header, signature: opening, ..Default::default() }).await?;
        let mut piece = vec![0; READ_CHUNK_BYTES];
        loop {
            let read = file.read(&mut piece).await.context("reading snapshot")?;
            if read == 0 {
                break;
            }
            tokio::time::sleep(delay).await;
            let data = piece[..read].to_vec();
            signer.update(&data);
            offer(&chunks, SnapshotChunk { data, ..Default::default() }).await?;
        }
        let signature = signer.finish();
        offer(&chunks, SnapshotChunk { signature, ..Default::default() }).await
    };
    let call = async {
        let chunks = futures_util::stream::poll_fn(move |cx| body.poll_recv(cx));
        let client = client(addr, SNAPSHOT_IDLE_TIMEOUT, tls);
        client.install_snapshot(chunks).await.context("installing snapshot on the peer")
    };
    tokio::try_join!(upload, call)?;
    Ok(())
}

/// Hand `chunk` to the request body, failing a transfer that makes no progress
/// for `SNAPSHOT_IDLE_TIMEOUT`.
async fn offer(chunks: &mpsc::Sender<SnapshotChunk>, chunk: SnapshotChunk) -> Result<()> {
    timeout(SNAPSHOT_IDLE_TIMEOUT, chunks.send(chunk))
        .await
        .with_context(|| format!("snapshot transfer stalled for {SNAPSHOT_IDLE_TIMEOUT:?}"))?
        .context("the peer ended the snapshot transfer")
}

pub(super) async fn receive(
    ranges: &Ranges,
    mut chunks: InboundStream<SnapshotChunk>,
) -> Result<(), ConnectError> {
    let first = chunks.next().await.ok_or(IncomingError::MissingEnvelope)?;
    let first = first.map_err(IncomingError::Stream)?;
    let (envelope, signer) = open(&ranges.transport().key, first.view())?;
    let range = envelope.range;
    let runtime = &ranges.get(range).ok_or(IncomingError::UnknownRange { range })?.runtime;
    let dir = snapshot::create_dir(&runtime.config().snapshot_dir()).map_err(internal)?;
    let incoming = runtime.incoming(&dir);
    stream_incoming(signer, chunks, incoming.path()).await?;
    let meta = snapshot::read_meta(incoming.path()).map_err(|error| {
        ConnectError::invalid_argument(format!("{:#}", anyhow::Error::new(error)))
    })?;
    let message = Message {
        from: envelope.from,
        to: runtime.member().node(),
        term: envelope.term,
        payload: Payload::InstallSnapshotRequest(InstallSnapshotRequest { meta }),
    };
    runtime
        .validate_message(&message, envelope.raft_addr)
        .map_err(|error| ConnectError::invalid_argument(error.to_string()))?;
    runtime.install_snapshot(message, incoming).await.map_err(internal)
}

/// Verify the first chunk's header against the signature beside it, so a
/// sender without the cluster's key is refused before the receive touches the
/// disk. The returned signer has taken the header and goes on over the data.
fn open(
    key: &RaftKey,
    chunk: &SnapshotChunkView<'_>,
) -> Result<(Envelope, RaftSigner), IncomingError> {
    if !chunk.data.is_empty() {
        return Err(IncomingError::Misordered);
    }
    let mut signer = key.signer().ok_or(IncomingError::Signer)?;
    signer.update(chunk.header);
    if !signer.clone().verify(chunk.signature) {
        return Err(IncomingError::InvalidSignature);
    }
    Ok((parse_envelope(chunk.header)?, signer))
}

/// Write the data of the chunks after the header to `path`, verifying the
/// signature over the header and every data.
/// Figure 5.3 steps 2 to 4 as one stream: Raft sees the request, and checks its term
/// (step 1), only after the whole file is on disk.
async fn stream_incoming(
    mut signer: RaftSigner,
    mut chunks: impl Stream<Item = Result<InboundChunk, ConnectError>> + Unpin,
    path: &Path,
) -> Result<(), IncomingError> {
    let mut file = File::create(path).await?;
    let mut signature = None;
    let mut received = 0_u64;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(IncomingError::Stream)?;
        let chunk = chunk.view();
        if signature.is_some() || !chunk.header.is_empty() {
            return Err(IncomingError::Misordered);
        }
        received += u64::try_from(chunk.data.len()).map_err(|_| IncomingError::TooLarge)?;
        if received > MAX_SNAPSHOT_BYTES {
            return Err(IncomingError::TooLarge);
        }
        signer.update(chunk.data);
        file.write_all(chunk.data).await?;
        if !chunk.signature.is_empty() {
            signature = Some(chunk.signature.to_owned());
        }
    }
    if !signer.verify(signature.as_deref().unwrap_or_default()) {
        return Err(IncomingError::InvalidSignature);
    }
    file.flush().await?;
    file.sync_all().await?;
    Ok(())
}

/// The header is one JSON line. Its newline keeps it from running into the data under the signature.
fn parse_envelope(header: &[u8]) -> Result<Envelope, IncomingError> {
    if header.len() > MAX_ENVELOPE_BYTES {
        return Err(IncomingError::EnvelopeTooLarge);
    }
    let Some(line) = header.strip_suffix(b"\n") else {
        return Err(IncomingError::MissingEnvelope);
    };
    serde_json::from_slice(line).map_err(IncomingError::InvalidEnvelope)
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> ConnectError {
    ConnectError::internal(format!("{:#}", anyhow::Error::new(error)))
}
