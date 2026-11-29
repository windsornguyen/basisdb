//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Snapshot transfer (dissertation chapter 5). The body is one JSON line
//! naming the sender and its term, then the bytes of the leader's
//! `snapshot/current`, so the receiver installs exactly the file that was sent.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use basisdb_raft::raft::{InstallSnapshotRequest, Message, Payload};
use basisdb_raft::{NodeId, SnapshotOutcome, Term};
use fs_err::tokio::File;
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::time::{Duration, timeout};
use tracing::{info, warn};

use super::{PeerTransport, Rejection, connect, expect_no_content, signature_header};
use crate::RaftKey;
use crate::auth::RaftSigner;
use crate::runtime::RaftRuntime;
use crate::snapshot;

// A transfer has no overall deadline, since a large snapshot may take minutes; only a stall fails it.
const SNAPSHOT_STALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ENVELOPE_BYTES: usize = 1024;
const READ_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    from: NodeId,
    term: Term,
}

#[derive(Debug, Error)]
enum IncomingError {
    #[error("snapshot body could not be read")]
    Body(#[source] axum::Error),
    #[error("snapshot file I/O failed")]
    Io(#[from] io::Error),
    #[error("snapshot body exceeds {MAX_SNAPSHOT_BYTES} bytes")]
    TooLarge,
    #[error("snapshot header line exceeds {MAX_ENVELOPE_BYTES} bytes")]
    EnvelopeTooLarge,
    #[error("snapshot body has no header line")]
    MissingEnvelope,
    #[error("snapshot header line is not a sender and term")]
    InvalidEnvelope(#[source] serde_json::Error),
    #[error("invalid Raft signature")]
    InvalidSignature,
    #[error("Raft key could not start a signature")]
    Signer,
}

impl IncomingError {
    fn rejection(&self) -> Rejection {
        let status = match self {
            Self::Io(_) | Self::Signer => StatusCode::INTERNAL_SERVER_ERROR,
            Self::InvalidSignature => StatusCode::UNAUTHORIZED,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Body(_)
            | Self::EnvelopeTooLarge
            | Self::MissingEnvelope
            | Self::InvalidEnvelope(_) => StatusCode::BAD_REQUEST,
        };
        (status, self.to_string())
    }
}

impl PeerTransport {
    /// Stream the snapshot file at `path` to `to` without waiting, then report how it ended.
    pub(crate) fn send_snapshot(&self, to: NodeId, from: NodeId, term: Term, path: PathBuf) {
        let reports = self.snapshot_reports.clone();
        let Some(addr) = self.address(to) else {
            warn!(to = to.0, "failed to send Raft snapshot to a node with no known address");
            let _ = reports.send((to, SnapshotOutcome::Failed));
            return;
        };
        let key = self.key.clone();
        let delay = self.snapshot_chunk_delay;
        tokio::spawn(async move {
            let envelope = Envelope { from, term };
            let outcome = match post_snapshot(addr, &key, &envelope, &path, delay).await {
                Ok(()) => {
                    info!(to = to.0, "sent Raft snapshot");
                    SnapshotOutcome::Delivered
                }
                Err(error) => {
                    warn!(error = %format!("{error:#}"), to = to.0, "failed to send Raft snapshot");
                    SnapshotOutcome::Failed
                }
            };
            // The runtime only stops listening once it has failed, when no report matters.
            let _ = reports.send((to, outcome));
        });
    }
}

async fn post_snapshot(
    addr: std::net::SocketAddr,
    key: &RaftKey,
    envelope: &Envelope,
    path: &Path,
    delay: Duration,
) -> Result<()> {
    let mut head = serde_json::to_vec(envelope).context("encoding snapshot header")?;
    head.push(b'\n');
    // One open handle serves both passes, so a newer snapshot renamed in meanwhile cannot mix in.
    let mut file = File::open(path).await.context("opening snapshot")?;
    let mut signer = key.signer().context("signing Raft snapshot")?;
    signer.update(&head);
    let mut chunk = vec![0; READ_CHUNK_BYTES];
    let mut file_len = 0_u64;
    loop {
        let read = file.read(&mut chunk).await.context("reading snapshot")?;
        if read == 0 {
            break;
        }
        signer.update(&chunk[..read]);
        file_len += u64::try_from(read).context("snapshot chunk length overflows u64")?;
    }
    file.rewind().await.context("rewinding snapshot")?;
    let head_len = u64::try_from(head.len()).context("snapshot header length overflows u64")?;
    let signature = signer.finish();
    let mut stream =
        within_stall_timeout(connect(addr, "/raft/snapshot", &signature, head_len + file_len))
            .await?;
    within_stall_timeout(async {
        stream.write_all(&head).await.context("writing snapshot header")
    })
    .await?;
    let mut copied = 0_u64;
    loop {
        let read = file.read(&mut chunk).await.context("reading snapshot")?;
        if read == 0 {
            break;
        }
        tokio::time::sleep(delay).await;
        let piece = &chunk[..read];
        within_stall_timeout(async {
            stream.write_all(piece).await.context("writing snapshot body")
        })
        .await?;
        copied += u64::try_from(read).context("snapshot chunk length overflows u64")?;
    }
    anyhow::ensure!(
        copied == file_len,
        "snapshot changed from {file_len} to {copied} bytes while sending"
    );
    within_stall_timeout(expect_no_content(stream, addr)).await
}

/// Fail a step of the transfer that makes no progress for `SNAPSHOT_STALL_TIMEOUT`.
async fn within_stall_timeout<T>(step: impl Future<Output = Result<T>>) -> Result<T> {
    timeout(SNAPSHOT_STALL_TIMEOUT, step)
        .await
        .with_context(|| format!("snapshot transfer stalled for {SNAPSHOT_STALL_TIMEOUT:?}"))?
}

pub(super) async fn receive(
    State(runtime): State<Arc<RaftRuntime>>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, Rejection> {
    let signature = signature_header(&headers)?;
    let _incoming = runtime.lock_incoming().await;
    let dir = snapshot::create_dir(&runtime.snapshot_dir()).map_err(internal)?;
    let path = snapshot::incoming_path(&dir);
    let signer = runtime.signer().ok_or_else(|| IncomingError::Signer.rejection())?;
    let envelope =
        stream_incoming(signer, body, &path, signature).await.map_err(|error| error.rejection())?;
    let meta = snapshot::read_meta(&path)
        .map_err(|error| (StatusCode::BAD_REQUEST, format!("{:#}", anyhow::Error::new(error))))?;
    let message = Message {
        from: envelope.from,
        to: runtime.node_id(),
        term: envelope.term,
        payload: Payload::InstallSnapshotRequest(InstallSnapshotRequest { meta }),
    };
    runtime
        .validate_message(&message)
        .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
    runtime.install_snapshot(message).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Write the body after its header line to `path`, verifying the signature over all of it.
/// Figure 5.3 steps 2 to 4 as one stream: Raft sees the request, and checks its term
/// (step 1), only after the whole file is on disk.
async fn stream_incoming(
    mut signer: RaftSigner,
    mut body: Body,
    path: &Path,
    signature: &str,
) -> Result<Envelope, IncomingError> {
    let mut file = File::create(path).await?;
    let mut head = Vec::new();
    let mut envelope = None;
    let mut received = 0_u64;
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.map_err(IncomingError::Body)?.into_data() else {
            continue;
        };
        received += u64::try_from(data.len()).map_err(|_| IncomingError::TooLarge)?;
        if received > MAX_SNAPSHOT_BYTES {
            return Err(IncomingError::TooLarge);
        }
        signer.update(&data);
        if envelope.is_some() {
            file.write_all(&data).await?;
            continue;
        }
        let Some(newline) = data.iter().position(|byte| *byte == b'\n') else {
            head.extend_from_slice(&data);
            if head.len() > MAX_ENVELOPE_BYTES {
                return Err(IncomingError::EnvelopeTooLarge);
            }
            continue;
        };
        head.extend_from_slice(&data[..newline]);
        envelope = Some(serde_json::from_slice(&head).map_err(IncomingError::InvalidEnvelope)?);
        file.write_all(&data[newline + 1..]).await?;
    }
    if !signer.verify(signature) {
        return Err(IncomingError::InvalidSignature);
    }
    let envelope = envelope.ok_or(IncomingError::MissingEnvelope)?;
    file.flush().await?;
    file.sync_all().await?;
    Ok(envelope)
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> Rejection {
    (StatusCode::INTERNAL_SERVER_ERROR, format!("{:#}", anyhow::Error::new(error)))
}
