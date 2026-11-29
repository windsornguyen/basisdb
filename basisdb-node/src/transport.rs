//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Raft peer HTTP transport.

mod snapshot;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use anyhow::{Context, Result};
use axum::Router as AxumRouter;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use basisdb_raft::raft::{Message, Payload};
use basisdb_raft::{NodeId, SnapshotOutcome};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Duration, timeout};
use tracing::warn;

use crate::RaftKey;
use crate::incarnation::{MemberId, Slot};
use crate::runtime::RaftRuntime;

const RAFT_RPC_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_RESPONSE_BYTES: u64 = 8 * 1024;
const MAX_RAFT_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
/// The largest command one message carries: base64 grows it by a third, and
/// 64 KiB stays free for the message around it.
pub(crate) const MAX_COMMAND_BYTES: usize = (MAX_RAFT_MESSAGE_BYTES - 64 * 1024) / 4 * 3;
pub(crate) const MAX_IN_FLIGHT_PER_PEER: usize = 16;
const SIGNATURE_HEADER: &str = "x-basisdb-raft-signature";

/// How a snapshot transfer to a follower ended.
pub(crate) type SnapshotReport = (NodeId, SnapshotOutcome);

struct Peer {
    addr: SocketAddr,
    permits: Arc<Semaphore>,
}

/// Routes by slot, so a member's messages reach whichever incarnation serves its slot.
pub(crate) struct PeerTransport {
    peers: RwLock<BTreeMap<Slot, Peer>>,
    key: RaftKey,
    snapshot_chunk_delay: Duration,
    /// Where each snapshot transfer's outcome goes, for the runtime to report to Raft.
    snapshot_reports: UnboundedSender<SnapshotReport>,
}

impl PeerTransport {
    pub(crate) fn new(
        key: RaftKey,
        snapshot_chunk_delay: Duration,
        snapshot_reports: UnboundedSender<SnapshotReport>,
    ) -> Self {
        Self { peers: RwLock::new(BTreeMap::new()), key, snapshot_chunk_delay, snapshot_reports }
    }

    /// Route messages for `slot` to `addr`, replacing any earlier address.
    pub(crate) fn add(&self, slot: Slot, addr: SocketAddr) {
        let peer = Peer { addr, permits: Arc::new(Semaphore::new(MAX_IN_FLIGHT_PER_PEER)) };
        write_peers(&self.peers).insert(slot, peer);
    }

    pub(crate) fn contains(&self, id: NodeId) -> bool {
        read_peers(&self.peers).contains_key(&MemberId::from(id).slot())
    }

    /// Send without waiting; Raft treats a dropped message as loss and retries.
    pub(crate) fn send(&self, message: Message) {
        let Some((addr, permit)) = self.reserve(message.to) else {
            return;
        };
        let key = self.key.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = post_raft_message(addr, &key, &message).await {
                warn!(%error, to = message.to.0, "failed to send Raft message");
            }
        });
    }

    /// Take a send slot for `to`, or log why the send is dropped.
    fn reserve(&self, to: NodeId) -> Option<(SocketAddr, OwnedSemaphorePermit)> {
        let peers = read_peers(&self.peers);
        let Some(peer) = peers.get(&MemberId::from(to).slot()) else {
            warn!(to = to.0, "dropping Raft message for a node with no known address");
            return None;
        };
        let Ok(permit) = peer.permits.clone().try_acquire_owned() else {
            warn!(to = to.0, "dropping Raft message at peer concurrency limit");
            return None;
        };
        Some((peer.addr, permit))
    }

    fn address(&self, to: NodeId) -> Option<SocketAddr> {
        read_peers(&self.peers).get(&MemberId::from(to).slot()).map(|peer| peer.addr)
    }
}

fn read_peers(peers: &RwLock<BTreeMap<Slot, Peer>>) -> RwLockReadGuard<'_, BTreeMap<Slot, Peer>> {
    match peers.read() {
        Ok(peers) => peers,
        Err(_poisoned) => std::process::abort(),
    }
}

fn write_peers(peers: &RwLock<BTreeMap<Slot, Peer>>) -> RwLockWriteGuard<'_, BTreeMap<Slot, Peer>> {
    match peers.write() {
        Ok(peers) => peers,
        Err(_poisoned) => std::process::abort(),
    }
}

pub(crate) fn raft_app(runtime: Arc<RaftRuntime>) -> AxumRouter {
    // The snapshot route sits outside the message size limit and counts its own bytes.
    let snapshots = AxumRouter::new().route("/raft/snapshot", post(snapshot::receive));
    AxumRouter::new()
        .route("/raft/message", post(receive_raft))
        .layer(DefaultBodyLimit::max(MAX_RAFT_MESSAGE_BYTES))
        .merge(snapshots)
        .with_state(runtime)
}

type Rejection = (StatusCode, String);

fn signature_header(headers: &HeaderMap) -> Result<&str, Rejection> {
    headers
        .get(SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
        .ok_or((StatusCode::UNAUTHORIZED, "missing Raft signature".to_owned()))
}

async fn receive_raft(
    State(runtime): State<Arc<RaftRuntime>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, Rejection> {
    let signature = signature_header(&headers)?;
    if !runtime.verify_signature(&body, signature) {
        return Err((StatusCode::UNAUTHORIZED, "invalid Raft signature".to_owned()));
    }
    let message: Message = serde_json::from_slice(&body)
        .map_err(|error| (StatusCode::BAD_REQUEST, format!("invalid Raft message: {error}")))?;
    // The request is only valid beside the snapshot bytes it describes.
    if matches!(message.payload, Payload::InstallSnapshotRequest(_)) {
        return Err((
            StatusCode::BAD_REQUEST,
            "InstallSnapshotRequest is accepted only on /raft/snapshot".to_owned(),
        ));
    }
    runtime
        .validate_message(&message)
        .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
    runtime
        .step(message)
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn post_raft_message(
    addr: SocketAddr,
    key: &RaftKey,
    message: &Message,
) -> Result<()> {
    timeout(RAFT_RPC_TIMEOUT, post_raft_message_inner(addr, key, message))
        .await
        .with_context(|| format!("Raft RPC to {addr} timed out"))?
}

async fn post_raft_message_inner(addr: SocketAddr, key: &RaftKey, message: &Message) -> Result<()> {
    let body = serde_json::to_vec(message).context("encoding Raft message")?;
    if body.len() > MAX_RAFT_MESSAGE_BYTES {
        anyhow::bail!("encoded Raft message exceeds {MAX_RAFT_MESSAGE_BYTES}-byte limit");
    }
    let signature = key.signature(&body).context("signing Raft message")?;
    let length = u64::try_from(body.len()).context("Raft message length overflows u64")?;
    let mut stream = connect(addr, "/raft/message", &signature, length).await?;
    stream.write_all(&body).await.context("writing Raft message body")?;
    expect_no_content(stream, addr).await
}

/// Open a connection to `addr` and write the head of a signed POST to `route`.
async fn connect(addr: SocketAddr, route: &str, signature: &str, length: u64) -> Result<TcpStream> {
    let mut stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("connecting to Raft peer {addr}"))?;
    let request = format!(
        "POST {route} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Content-Type: application/json\r\n\
         {SIGNATURE_HEADER}: {signature}\r\n\
         Content-Length: {length}\r\n\
         Connection: close\r\n\
         \r\n"
    );
    stream.write_all(request.as_bytes()).await.context("writing Raft request headers")?;
    Ok(stream)
}

async fn expect_no_content(stream: TcpStream, addr: SocketAddr) -> Result<()> {
    let mut response = Vec::new();
    stream
        .take(MAX_RESPONSE_BYTES)
        .read_to_end(&mut response)
        .await
        .context("reading Raft message response")?;
    if response.starts_with(b"HTTP/1.1 204") {
        return Ok(());
    }

    let response = String::from_utf8_lossy(&response);
    anyhow::bail!("Raft peer {addr} rejected message: {response}");
}

#[cfg(test)]
mod tests {
    use basisdb_raft::raft::{AppendRequest, Entry, EntryPayload, Payload};
    use basisdb_raft::{Command, NodeId};

    use super::*;
    use crate::command::{
        KvCommand, KvEntry, MAX_ETAG_BYTES, MAX_KEY_BYTES, MAX_NAMESPACE_BYTES, MAX_VALUE_BYTES,
    };

    #[test]
    fn invariant_largest_command_fits_one_raft_message() {
        let put = KvCommand::Put {
            client_id: u64::MAX,
            sequence: u64::MAX,
            namespace: "\u{1}".repeat(MAX_NAMESPACE_BYTES),
            key: "\u{1}".repeat(MAX_KEY_BYTES),
            body: vec![u8::MAX; MAX_VALUE_BYTES],
            if_match: "\u{1}".repeat(MAX_ETAG_BYTES),
            if_none_match: false,
        };
        let table = "a".repeat(63);
        let empty = KvCommand::Ingest { table: table.clone(), lines: vec![String::new()] };
        let padding = MAX_COMMAND_BYTES - serde_json::to_vec(&empty).unwrap().len();
        let ingest = KvCommand::Ingest { table, lines: vec!["a".repeat(padding)] };
        assert_eq!(MAX_COMMAND_BYTES, serde_json::to_vec(&ingest).unwrap().len());
        for command in [put, ingest] {
            let entry = KvEntry { at_ms: u64::MAX, command };
            assert_fits(Command(serde_json::to_vec(&entry).unwrap()));
        }
    }

    fn assert_fits(command: Command) {
        let message = Message {
            from: NodeId(u64::MAX),
            to: NodeId(u64::MAX),
            term: u64::MAX,
            payload: Payload::AppendRequest(AppendRequest {
                prev_log_index: u64::MAX,
                prev_log_term: u64::MAX,
                entries: vec![Entry {
                    term: u64::MAX,
                    index: u64::MAX,
                    payload: EntryPayload::Command(command),
                }],
                leader_commit: u64::MAX,
            }),
        };

        let encoded = serde_json::to_vec(&message).unwrap();

        assert!(encoded.len() <= MAX_RAFT_MESSAGE_BYTES, "encoded {} bytes", encoded.len());
    }
}
