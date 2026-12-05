//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Raft peer transport: the `basisdb.raft.v1.RaftService` Connect service.
//! Each peer gets two long-lived message streams, one for appends and one for
//! every other message, and, on a connection of its own, each snapshot
//! transfer, so neither a large append nor a transfer delays heartbeats or votes.
//! Every range on a node shares these streams, and each message names its range.

mod snapshot;

use std::collections::BTreeMap;
use std::net::SocketAddr;
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use anyhow::{Context, Result, anyhow};
use axum::Router as AxumRouter;
use axum::http::Uri;
use basisdb_proto::generated::basisdb::raft::v1::{
    Ack, Envelope, EnvelopeView, RAFT_SERVICE_INSTALL_SNAPSHOT_SPEC, RAFT_SERVICE_STREAM_SPEC,
    RaftService, RaftServiceClient, RaftServiceExt, SnapshotChunk,
};
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::{
    ConnectError, ErrorCode, InboundStream, Limits, RequestContext, Response,
    Router as ConnectRouter, ServiceResult,
};
use dedalus_raft::raft::{Message, Payload};
use dedalus_raft::{NodeId, SnapshotOutcome};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, Instant, sleep};
use tracing::{debug, warn};

use crate::RaftKey;
use crate::auth::RaftSigner;
use crate::incarnation::{MemberId, Slot};
use crate::range::{RangeId, Ranges};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a peer may leave an HTTP/2 ping unanswered before its message stream is torn down.
const RAFT_RPC_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_RAFT_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
/// Room in an `Envelope` for its signature and protobuf framing.
const ENVELOPE_OVERHEAD_BYTES: usize = 1024;
/// The largest command one message carries: base64 grows it by a third, and
/// 64 KiB stays free for the message around it.
pub(crate) const MAX_COMMAND_BYTES: usize = (MAX_RAFT_MESSAGE_BYTES - 64 * 1024) / 4 * 3;
pub(crate) const MAX_IN_FLIGHT_PER_PEER: usize = 16;
/// Messages waiting for a peer's stream, as etcd bounds its stream channel.
const MAX_QUEUED_MESSAGES: usize = 4096;
/// Each connection carries one call: a peer's message stream, or one snapshot transfer.
const CALLS_PER_CONNECTION: usize = 1;
const MIN_BACKOFF: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(1);

/// How a snapshot transfer to a follower ended.
pub(crate) type SnapshotReport = (NodeId, SnapshotOutcome);
/// Where a range takes the outcomes of its snapshot transfers.
pub(crate) type Reporter = Box<dyn Fn(SnapshotReport) + Send + Sync>;

/// One Raft message and the range whose group it belongs to.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct RangeMessage {
    pub(crate) range: RangeId,
    pub(crate) message: Message,
}

type RaftClient = RaftServiceClient<SharedHttp2Connection>;

struct Peer {
    addr: SocketAddr,
    /// Taken from the peer's own signed messages rather than from the log, a
    /// snapshot or the config, so it routes messages but does not make the
    /// slot known.
    advertised: bool,
    /// Appends, in order. Dropping a sender ends its stream task.
    appends: mpsc::Sender<RangeMessage>,
    /// Every other message, so none waits behind an append, as etcd's rafthttp streams `MsgApp` apart.
    control: mpsc::Sender<RangeMessage>,
}

/// Routes by slot, so a member's messages reach whichever incarnation serves its slot.
pub(crate) struct PeerTransport {
    peers: RwLock<BTreeMap<Slot, Peer>>,
    key: RaftKey,
    tls: Option<Arc<rustls::ClientConfig>>,
    /// This node's advertised Raft address, which every envelope and snapshot
    /// header carries so a peer that has not learned it can still reply.
    raft_addr: SocketAddr,
    snapshot_chunk_delay: Duration,
    /// Where each range's snapshot transfer outcomes go, for its runtime to report to Raft.
    snapshot_reports: RwLock<BTreeMap<RangeId, Reporter>>,
    /// Messages dropped at a full peer queue since boot.
    dropped: AtomicU64,
    /// Messages dropped for a range this node does not host, since boot.
    unrouted: AtomicU64,
    /// Set once the node stops serving, so inbound streams end and the server can drain.
    stopping: watch::Sender<bool>,
    #[cfg(test)]
    drop_inbound: AtomicBool,
    #[cfg(test)]
    drop_outbound: AtomicBool,
}

impl PeerTransport {
    pub(crate) fn new(
        key: RaftKey,
        raft_addr: SocketAddr,
        snapshot_chunk_delay: Duration,
        tls: Option<Arc<rustls::ClientConfig>>,
    ) -> Self {
        Self {
            peers: RwLock::new(BTreeMap::new()),
            key,
            tls,
            raft_addr,
            snapshot_chunk_delay,
            snapshot_reports: RwLock::new(BTreeMap::new()),
            dropped: AtomicU64::new(0),
            unrouted: AtomicU64::new(0),
            stopping: watch::Sender::new(false),
            #[cfg(test)]
            drop_inbound: AtomicBool::new(false),
            #[cfg(test)]
            drop_outbound: AtomicBool::new(false),
        }
    }

    /// Drop inbound or outbound Raft messages to simulate a network partition in tests.
    #[cfg(test)]
    pub(crate) fn isolate(&self, inbound: bool, outbound: bool) {
        self.drop_inbound.store(inbound, Ordering::Release);
        self.drop_outbound.store(outbound, Ordering::Release);
    }

    /// Where `range`'s snapshot transfer outcomes arrive.
    pub(crate) fn register(&self, range: RangeId, reporter: Reporter) {
        match self.snapshot_reports.write() {
            Ok(mut reports) => reports.insert(range, reporter),
            Err(_poisoned) => std::process::abort(),
        };
    }

    fn report(&self, range: RangeId, report: SnapshotReport) {
        let reports = match self.snapshot_reports.read() {
            Ok(reports) => reports,
            Err(_poisoned) => std::process::abort(),
        };
        if let Some(reporter) = reports.get(&range) {
            reporter(report);
        }
    }

    /// Route messages for `slot` to `addr` over fresh streams, replacing any earlier
    /// ones, so a member that rejoins at the same address is never sent down a
    /// connection to the process it replaced.
    pub(crate) fn add(&self, slot: Slot, addr: SocketAddr) {
        let peer = self.connect(addr, false);
        write_peers(&self.peers).insert(slot, peer);
    }

    /// Route `slot` to `addr`, the address its own signed message advertised,
    /// while nothing else routes it. A slot the log, a snapshot or the config
    /// routed keeps that route, and the next `add` replaces this one.
    pub(crate) fn route_reply(&self, slot: Slot, addr: SocketAddr) {
        let routed = |peer: Option<&Peer>| peer.is_some_and(|p| !p.advertised || p.addr == addr);
        if routed(read_peers(&self.peers).get(&slot)) {
            return;
        }
        let mut peers = write_peers(&self.peers);
        if !routed(peers.get(&slot)) {
            debug!(%slot, %addr, "routing replies to a peer at the address it advertised");
            peers.insert(slot, self.connect(addr, true));
        }
    }

    fn connect(&self, addr: SocketAddr, advertised: bool) -> Peer {
        let (appends, outbox) = mpsc::channel(MAX_QUEUED_MESSAGES);
        tokio::spawn(stream_messages(addr, self.sealer(), outbox, self.tls.clone()));
        let (control, outbox) = mpsc::channel(MAX_QUEUED_MESSAGES);
        tokio::spawn(stream_messages(addr, self.sealer(), outbox, self.tls.clone()));
        Peer { addr, advertised, appends, control }
    }

    fn sealer(&self) -> Sealer {
        Sealer { key: self.key.clone(), raft_addr: self.raft_addr }
    }

    /// Whether the log, a snapshot or the config routes the slot of `id`.
    pub(crate) fn contains(&self, id: NodeId) -> bool {
        read_peers(&self.peers).get(&MemberId::from(id).slot()).is_some_and(|peer| !peer.advertised)
    }

    /// Queue without waiting; Raft treats a dropped message as loss and retries.
    pub(crate) fn send(&self, range: RangeId, message: Message) {
        #[cfg(test)]
        if self.drop_outbound.load(Ordering::Acquire) {
            return;
        }
        let to = message.to;
        let peers = read_peers(&self.peers);
        let Some(peer) = peers.get(&MemberId::from(to).slot()) else {
            warn!(to = to.0, "dropping Raft message for a node with no known address");
            return;
        };
        let lane = match message.payload {
            Payload::AppendRequest(_) => &peer.appends,
            _ => &peer.control,
        };
        if lane.try_send(RangeMessage { range, message }).is_err() {
            let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            debug!(to = to.0, dropped, "dropping Raft message at a full peer queue");
        }
    }

    /// End every inbound stream, which peers would otherwise hold open through a drain.
    pub(crate) fn stop(&self) {
        self.stopping.send_replace(true);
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

/// A client over one HTTP/2 connection, dialed on its first call.
fn client(
    addr: SocketAddr,
    keep_alive_timeout: Duration,
    tls: Option<Arc<rustls::ClientConfig>>,
) -> RaftClient {
    let uri = peer_uri(addr, tls.is_some());
    let builder = Http2Connection::builder()
        .tcp_connect_timeout(CONNECT_TIMEOUT)
        .establishment_timeout(CONNECT_TIMEOUT)
        .keep_alive_interval(RAFT_RPC_TIMEOUT)
        .keep_alive_timeout(keep_alive_timeout)
        .keep_alive_while_idle(true);
    let connection = match tls {
        Some(tls) => builder.lazy_tls(uri.clone(), tls),
        None => builder.lazy_plaintext(uri.clone()),
    }
    .shared(CALLS_PER_CONNECTION);
    RaftServiceClient::new(connection, ClientConfig::new(uri))
}

fn peer_uri(addr: SocketAddr, tls: bool) -> Uri {
    let scheme = if tls { "https" } else { "http" };
    match format!("{scheme}://{addr}").parse() {
        Ok(uri) => uri,
        // Every socket address prints as a valid URI authority.
        Err(_) => std::process::abort(),
    }
}

/// Keep one `Stream` call open to `addr`, reconnecting with backoff, until the queue closes.
/// Each attempt dials afresh, so a broken connection is never reused.
async fn stream_messages(
    addr: SocketAddr,
    sealer: Sealer,
    mut outbox: mpsc::Receiver<RangeMessage>,
    tls: Option<Arc<rustls::ClientConfig>>,
) {
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = Instant::now();
        let Err(error) =
            carry(&client(addr, RAFT_RPC_TIMEOUT, tls.clone()), &sealer, &mut outbox).await
        else {
            return;
        };
        warn!(error = %format!("{error:#}"), %addr, "Raft message stream to a peer ended");
        // What was queued for the broken stream is in flight; Raft retransmits it.
        while outbox.try_recv().is_ok() {}
        if started.elapsed() > MAX_BACKOFF {
            backoff = MIN_BACKOFF;
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Carry queued messages over one `Stream` call until the queue closes, or
/// fail when either side ends the call first.
async fn carry(
    client: &RaftClient,
    sealer: &Sealer,
    outbox: &mut mpsc::Receiver<RangeMessage>,
) -> Result<()> {
    let mut held = None;
    // Dial only once there is something to send, so a node never dials itself.
    let Some(mut batch) = next_batch(outbox, &mut held).await else {
        return Ok(());
    };
    let (frames, mut body) = mpsc::channel::<Envelope>(1);
    let call = client.stream(futures_util::stream::poll_fn(move |cx| body.poll_recv(cx)));
    let pump = async {
        loop {
            frames.send(sealer.seal(&batch)?).await.context("the request body closed")?;
            let Some(next) = next_batch(outbox, &mut held).await else {
                return Ok(());
            };
            batch = next;
        }
    };
    tokio::select! {
        pumped = pump => pumped,
        called = call => match called {
            Ok(_) => Err(anyhow!("the peer ended the stream")),
            Err(error) => Err(error.into()),
        },
    }
}

/// Wait for one message, then take whatever else is queued that fits one envelope.
/// A message that does not fit waits in `held` for the next envelope.
async fn next_batch(
    outbox: &mut mpsc::Receiver<RangeMessage>,
    held: &mut Option<Box<RawValue>>,
) -> Option<Vec<Box<RawValue>>> {
    let mut batch = Vec::from_iter(held.take());
    while batch.is_empty() {
        batch.extend(encode(&outbox.recv().await?));
    }
    // A JSON array's brackets, then each element and its comma.
    let mut len = 1 + batch.iter().map(|message| message.get().len() + 1).sum::<usize>();
    while let Ok(message) = outbox.try_recv() {
        let Some(encoded) = encode(&message) else {
            continue;
        };
        len += encoded.get().len() + 1;
        if len > MAX_RAFT_MESSAGE_BYTES {
            *held = Some(encoded);
            break;
        }
        batch.push(encoded);
    }
    Some(batch)
}

fn encode(message: &RangeMessage) -> Option<Box<RawValue>> {
    let encoded = match serde_json::value::to_raw_value(message) {
        Ok(encoded) => encoded,
        Err(error) => {
            warn!(%error, to = message.message.to.0, "failed to encode Raft message");
            return None;
        }
    };
    if encoded.get().len() + 2 > MAX_RAFT_MESSAGE_BYTES {
        warn!(
            to = message.message.to.0,
            "dropping Raft message over the {MAX_RAFT_MESSAGE_BYTES}-byte limit"
        );
        return None;
    }
    Some(encoded)
}

/// What a node signs its envelopes with and advertises in them.
struct Sealer {
    key: RaftKey,
    raft_addr: SocketAddr,
}

impl Sealer {
    fn seal(&self, batch: &[Box<RawValue>]) -> Result<Envelope> {
        let messages = serde_json::to_vec(batch).context("encoding Raft messages")?;
        let sender_raft_addr = self.raft_addr.to_string();
        let mut signer = self.key.signer().context("signing Raft messages")?;
        sign_envelope(&mut signer, &sender_raft_addr, &messages);
        let signature = signer.finish();
        Ok(Envelope { messages, signature, sender_raft_addr, ..Default::default() })
    }
}

/// The address, then a newline no address contains, then the messages, so
/// neither can be moved into the other under one signature.
fn sign_envelope(signer: &mut RaftSigner, sender_raft_addr: &str, messages: &[u8]) {
    signer.update(sender_raft_addr.as_bytes());
    signer.update(b"\n");
    signer.update(messages);
}

#[derive(Debug, Error)]
enum EnvelopeError {
    #[error("invalid Raft signature")]
    Signature,
    #[error("sender_raft_addr {addr:?} is not an IP address and port")]
    SenderAddress { addr: String },
    #[error("invalid Raft messages")]
    Messages(#[source] serde_json::Error),
}

impl From<EnvelopeError> for ConnectError {
    fn from(error: EnvelopeError) -> Self {
        let code = match &error {
            EnvelopeError::Signature => ErrorCode::Unauthenticated,
            EnvelopeError::SenderAddress { .. } | EnvelopeError::Messages(_) => {
                ErrorCode::InvalidArgument
            }
        };
        Self::new(code, format!("{:#}", anyhow::Error::new(error)))
    }
}

/// Verify an envelope's signature, then decode the sender's address and the
/// messages it carries.
fn open(
    envelope: &EnvelopeView<'_>,
    key: &RaftKey,
) -> Result<(SocketAddr, Vec<RangeMessage>), EnvelopeError> {
    let mut signer = key.signer().ok_or(EnvelopeError::Signature)?;
    sign_envelope(&mut signer, envelope.sender_raft_addr, envelope.messages);
    if !signer.verify(envelope.signature) {
        return Err(EnvelopeError::Signature);
    }
    let sender = envelope
        .sender_raft_addr
        .parse()
        .map_err(|_| EnvelopeError::SenderAddress { addr: envelope.sender_raft_addr.to_owned() })?;
    let messages = serde_json::from_slice(envelope.messages).map_err(EnvelopeError::Messages)?;
    Ok((sender, messages))
}

struct RaftServer {
    ranges: Arc<Ranges>,
}

pub(crate) fn raft_app(ranges: Arc<Ranges>) -> AxumRouter {
    let envelope =
        Limits::default().with_max_message_size(MAX_RAFT_MESSAGE_BYTES + ENVELOPE_OVERHEAD_BYTES);
    let chunk = Limits::default().with_max_message_size(snapshot::MAX_CHUNK_BYTES);
    let connect = RaftServiceExt::register(Arc::new(RaftServer { ranges }), ConnectRouter::new())
        .with_route_limits(RAFT_SERVICE_STREAM_SPEC.procedure, envelope)
        .with_route_limits(RAFT_SERVICE_INSTALL_SNAPSHOT_SPEC.procedure, chunk);
    AxumRouter::new().fallback_service(connect.into_axum_service())
}

impl RaftServer {
    fn step(
        &self,
        sender: SocketAddr,
        RangeMessage { range, message }: RangeMessage,
    ) -> Result<(), ConnectError> {
        #[cfg(test)]
        if self.ranges.transport().drop_inbound.load(Ordering::Acquire) {
            return Ok(());
        }
        // The request is only valid beside the snapshot bytes it describes.
        if matches!(message.payload, Payload::InstallSnapshotRequest(_)) {
            return Err(ConnectError::invalid_argument(
                "InstallSnapshotRequest is accepted only by InstallSnapshot",
            ));
        }
        // Raft retries a lost message, so one for a range this node does not
        // host is dropped, as a message is before its range exists.
        let Some(range) = self.ranges.get(range) else {
            let unrouted = self.ranges.transport().unrouted.fetch_add(1, Ordering::Relaxed) + 1;
            debug!(%range, unrouted, "dropping Raft message for a range this node does not host");
            return Ok(());
        };
        // A stream carries messages for every incarnation of this slot, so one
        // for a retired incarnation is lost alone rather than ending the stream.
        if let Err(error) = range.runtime.validate_message(&message, sender) {
            debug!(%error, from = message.from.0, "dropping invalid Raft message");
            return Ok(());
        }
        range.runtime.step(message).map_err(|error| ConnectError::internal(error.to_string()))
    }
}

#[allow(refining_impl_trait)]
impl RaftService for RaftServer {
    /// Step each message of each envelope in the order the peer sent them,
    /// until the peer ends the stream or this node stops serving.
    async fn stream(
        &self,
        _ctx: RequestContext,
        mut envelopes: InboundStream<Envelope>,
    ) -> ServiceResult<Ack> {
        let transport = self.ranges.transport();
        let mut stopping = transport.stopping.subscribe();
        loop {
            // Only the wait for the next envelope is cut short, never a step.
            let envelope = tokio::select! {
                envelope = envelopes.next() => envelope,
                _ = stopping.wait_for(|stopping| *stopping) => None,
            };
            let Some(envelope) = envelope else {
                return Response::ok(Ack::default());
            };
            let envelope = envelope?;
            let (sender, messages) = open(envelope.view(), &transport.key)?;
            for message in messages {
                self.step(sender, message)?;
            }
        }
    }

    async fn install_snapshot(
        &self,
        _ctx: RequestContext,
        chunks: InboundStream<SnapshotChunk>,
    ) -> ServiceResult<Ack> {
        snapshot::receive(&self.ranges, chunks).await?;
        Response::ok(Ack::default())
    }
}

#[cfg(test)]
mod tests;
