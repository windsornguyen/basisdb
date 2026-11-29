//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::net::Ipv4Addr;

use basisdb_core::SharedString;
use basisdb_storage::StorageOptions;
use connectrpc::ErrorCode;
use connectrpc::client::stream_iter;
use dedalus_raft::Command;
use dedalus_raft::raft::{AppendRequest, Entry, EntryPayload};
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio::time::timeout;

use super::*;
use crate::command::{KvCommand, KvEntry, KvState};
use crate::config::NodeConfig;
use crate::incarnation::Durability;
use crate::v1::{MAX_ETAG_BYTES, MAX_KEY_BYTES, MAX_NAMESPACE_BYTES, MAX_VALUE_BYTES};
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
    let ingest = |line: String| KvCommand::Ingest {
        client_id: u64::MAX,
        sequence: u64::MAX,
        table: table.clone(),
        lines: vec![line],
    };
    let padding = MAX_COMMAND_BYTES - serde_json::to_vec(&ingest(String::new())).unwrap().len();
    let ingest = ingest("a".repeat(padding));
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

/// Scenario: a peer holding a different key opens both RPCs against a node.
/// Witness: each is refused as unauthenticated, as are envelopes and
/// snapshots that carry no signature at all, so no forged byte steps Raft.
#[tokio::test]
async fn invariant_peer_rpcs_refuse_bad_signatures() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    let runtime = Arc::new(RaftRuntime::open(lone_config(dir.path(), addr)?, state()).await?);
    let server = tokio::spawn(axum::serve(listener, raft_app(runtime)).into_future());
    let peer = client(addr, RAFT_RPC_TIMEOUT);
    let wrong = RaftKey::from_hex(&"02".repeat(32))?;

    let forged = seal(&wrong, &[])?;
    let unsigned = Envelope { messages: b"[]".to_vec(), ..Default::default() };
    for envelope in [forged, unsigned] {
        let refused = peer.stream(stream_iter([envelope])).await;
        assert_eq!(Some(ErrorCode::Unauthenticated), refused.err().map(|error| error.code));
    }
    let header = b"{\"from\":1,\"term\":1}\n".to_vec();
    let mut signer = wrong.signer().ok_or_else(|| anyhow!("no signer"))?;
    signer.update(&header);
    for signature in [signer.finish(), String::new()] {
        let chunks = [
            SnapshotChunk { header: header.clone(), ..Default::default() },
            SnapshotChunk { signature, ..Default::default() },
        ];
        let refused = peer.install_snapshot(stream_iter(chunks)).await;
        assert_eq!(Some(ErrorCode::Unauthenticated), refused.err().map(|error| error.code));
    }
    server.abort();
    Ok(())
}

/// Scenario: a burst that fills a peer's queue is sent faster than one
/// envelope carries it. Witness: the peer receives every message once, in
/// send order, across however many envelopes the batching cut it into.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_messages_from_one_peer_arrive_in_send_order() -> anyhow::Result<()> {
    let key = RaftKey::from_hex(&"01".repeat(32))?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    let (received, mut arrivals) = mpsc::unbounded_channel();
    let recorder = Arc::new(Recorder { key: key.clone(), received });
    let app = AxumRouter::new().fallback_service(
        RaftServiceExt::register(recorder, ConnectRouter::new()).into_axum_service(),
    );
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let (reports, _unread) = mpsc::unbounded_channel();
    let transport = PeerTransport::new(key, Duration::ZERO, reports);
    let to = MemberId::first(Slot(1)).node();
    transport.add(Slot(1), addr);

    let burst = u64::try_from(MAX_QUEUED_MESSAGES)?;
    for term in 0..burst {
        transport.send(heartbeat(to, term));
    }
    let mut terms = Vec::new();
    while terms.len() < MAX_QUEUED_MESSAGES {
        let message = timeout(Duration::from_secs(10), arrivals.recv())
            .await?
            .ok_or_else(|| anyhow!("the recorder stopped"))?;
        terms.push(message.term);
    }

    assert_eq!((0..burst).collect::<Vec<_>>(), terms);
    server.abort();
    Ok(())
}

/// A peer that records what it receives, through the same `open` a node uses.
struct Recorder {
    key: RaftKey,
    received: mpsc::UnboundedSender<Message>,
}

#[allow(refining_impl_trait)]
impl RaftService for Recorder {
    async fn stream(
        &self,
        _ctx: RequestContext,
        mut envelopes: InboundStream<Envelope>,
    ) -> ServiceResult<Ack> {
        while let Some(envelope) = envelopes.next().await {
            let envelope = envelope?;
            for message in
                open(envelope.view(), |body, signature| self.key.verify(body, signature))?
            {
                let _ = self.received.send(message);
            }
        }
        Response::ok(Ack::default())
    }

    fn install_snapshot(
        &self,
        _ctx: RequestContext,
        _chunks: InboundStream<SnapshotChunk>,
    ) -> impl Future<Output = ServiceResult<Ack>> + Send {
        std::future::ready(Err(ConnectError::unimplemented("the recorder takes no snapshots")))
    }
}

fn heartbeat(to: NodeId, term: u64) -> Message {
    let append = AppendRequest {
        prev_log_index: 0,
        prev_log_term: 0,
        entries: Vec::new(),
        leader_commit: 0,
    };
    Message {
        from: MemberId::first(Slot(0)).node(),
        to,
        term,
        payload: Payload::AppendRequest(append),
    }
}

fn state() -> Arc<RwLock<KvState>> {
    Arc::new(RwLock::new(KvState::new()))
}

fn lone_config(dir: &std::path::Path, raft_addr: SocketAddr) -> anyhow::Result<NodeConfig> {
    let slot = Slot(0);
    Ok(NodeConfig {
        slot,
        client_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        raft_addr,
        peers: BTreeMap::from([(slot, raft_addr)]),
        client_peers: BTreeMap::new(),
        raft_key: RaftKey::from_hex(&"01".repeat(32))?,
        storage: StorageOptions {
            name: SharedString::literal("test"),
            data_dir: SharedString::from(dir.to_string_lossy()),
        },
        consensus: crate::raft_config(slot),
        durability: Durability::Stable,
        join: false,
        snapshot_entries: 8192,
        auth: crate::ClientAuth::Open,
        sql_addr: None,
        snapshot_chunk_delay: Duration::ZERO,
        store: crate::config::StoreConfig::default(),
    })
}
