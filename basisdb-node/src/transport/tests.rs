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
use tokio::time::timeout;

use super::*;
use crate::command::{KvCommand, KvEntry};
use crate::config::NodeConfig;
use crate::incarnation::Durability;
use crate::range::{RangeId, Ranges};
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
    // The line's length prefix grows from one varint byte to three past 16,383 bytes.
    let padding =
        MAX_COMMAND_BYTES - postcard::to_stdvec(&ingest(String::new())).unwrap().len() - 2;
    let ingest = ingest("a".repeat(padding));
    assert_eq!(MAX_COMMAND_BYTES, postcard::to_stdvec(&ingest).unwrap().len());
    for command in [put, ingest] {
        let entry = KvEntry { at_ms: u64::MAX, command };
        assert_fits(Command(postcard::to_stdvec(&entry).unwrap()));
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
    let (ranges, _, _) = Ranges::open_first(&lone_config(dir.path(), addr)?).await?;
    let server = tokio::spawn(axum::serve(listener, raft_app(ranges)).into_future());
    let peer = client(addr, RAFT_RPC_TIMEOUT, None);
    let wrong = RaftKey::from_hex(&"02".repeat(32))?;

    let forged = Sealer { key: wrong.clone(), raft_addr: addr }.seal(&[])?;
    let unsigned = Envelope {
        messages: b"[]".to_vec(),
        sender_raft_addr: addr.to_string(),
        ..Default::default()
    };
    for envelope in [forged, unsigned] {
        let refused = peer.stream(stream_iter([envelope])).await;
        assert_eq!(Some(ErrorCode::Unauthenticated), refused.err().map(|error| error.code));
    }
    let header = format!("{{\"range\":1,\"from\":1,\"raft_addr\":\"{addr}\",\"term\":1}}\n");
    let header = header.into_bytes();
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

/// Scenario: a sender without the cluster's key opens a snapshot transfer
/// for a hosted range, sends one full chunk of data and holds the stream open.
/// Witness: the node refuses it as unauthenticated while the stream is still
/// open, and no path under its data directory appeared or changed length, so
/// an unauthenticated sender cannot spend the node's disk.
#[tokio::test]
async fn invariant_unauthenticated_snapshots_write_nothing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    let (ranges, _, _) = Ranges::open_first(&lone_config(dir.path(), addr)?).await?;
    let server = tokio::spawn(axum::serve(listener, raft_app(ranges)).into_future());
    let before = disk(dir.path())?;

    let header = format!("{{\"range\":1,\"from\":1,\"raft_addr\":\"{addr}\",\"term\":1}}\n");
    let (chunks, mut body) = mpsc::channel(2);
    chunks.send(SnapshotChunk { header: header.into_bytes(), ..Default::default() }).await?;
    chunks.send(SnapshotChunk { data: vec![0; FORGED_BYTES], ..Default::default() }).await?;
    let peer = client(addr, RAFT_RPC_TIMEOUT, None);
    let mut call = tokio::spawn(async move {
        let body = futures_util::stream::poll_fn(move |cx| body.poll_recv(cx));
        peer.install_snapshot(body).await.err().map(|error| error.code)
    });
    let refused = timeout(REFUSAL_TIMEOUT, &mut call).await;
    let after = disk(dir.path())?;

    assert_eq!(before, after, "an unauthenticated snapshot stream wrote under the data directory");
    assert_eq!(Some(ErrorCode::Unauthenticated), refused??);
    drop(chunks);
    server.abort();
    Ok(())
}

/// One chunk of forged snapshot data, the size a sender reads at a time.
const FORGED_BYTES: usize = 64 * 1024;
/// Far longer than a local refusal takes, so only a receiver that waits for more input reaches it.
const REFUSAL_TIMEOUT: Duration = Duration::from_secs(2);

/// Every path under `dir`, with each file's length, so a comparison sees any write.
fn disk(dir: &std::path::Path) -> anyhow::Result<BTreeMap<std::path::PathBuf, u64>> {
    let mut found = BTreeMap::new();
    for entry in fs_err::read_dir(dir)? {
        let entry = entry?;
        let len = if entry.file_type()?.is_dir() {
            found.extend(disk(&entry.path())?);
            0
        } else {
            entry.metadata()?.len()
        };
        found.insert(entry.path(), len);
    }
    Ok(found)
}

/// Scenario: a peer holding the cluster's key sends envelopes whose advertised
/// address is missing or is not an IP address and port. Witness: each is
/// refused as an invalid argument, so no message from a sender this node
/// could not answer steps Raft.
#[tokio::test]
async fn invariant_envelopes_without_a_sender_address_are_refused() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    let config = lone_config(dir.path(), addr)?;
    let (ranges, _, _) = Ranges::open_first(&config).await?;
    let server = tokio::spawn(axum::serve(listener, raft_app(ranges)).into_future());
    let peer = client(addr, RAFT_RPC_TIMEOUT, None);

    for sender_raft_addr in ["", "node-4:19091"] {
        let mut signer = config.raft_key.signer().ok_or_else(|| anyhow!("no signer"))?;
        sign_envelope(&mut signer, sender_raft_addr, b"[]");
        let envelope = Envelope {
            messages: b"[]".to_vec(),
            signature: signer.finish(),
            sender_raft_addr: sender_raft_addr.to_owned(),
            ..Default::default()
        };
        let refused = peer.stream(stream_iter([envelope])).await;
        assert_eq!(Some(ErrorCode::InvalidArgument), refused.err().map(|error| error.code));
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
    let transport =
        PeerTransport::new(key, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), Duration::ZERO, None);
    let to = MemberId::first(Slot(1)).node();
    transport.add(Slot(1), addr);

    let burst = u64::try_from(MAX_QUEUED_MESSAGES)?;
    for term in 0..burst {
        transport.send(RangeId(1), heartbeat(to, term));
    }
    let mut terms = Vec::new();
    while terms.len() < MAX_QUEUED_MESSAGES {
        let message = timeout(Duration::from_secs(10), arrivals.recv())
            .await?
            .ok_or_else(|| anyhow!("the recorder stopped"))?;
        terms.push(message.message.term);
    }

    assert_eq!((0..burst).collect::<Vec<_>>(), terms);
    server.abort();
    Ok(())
}

/// A peer that records what it receives, through the same `open` a node uses.
struct Recorder {
    key: RaftKey,
    received: mpsc::UnboundedSender<RangeMessage>,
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
            let (_, messages) = open(envelope.view(), &self.key)?;
            for message in messages {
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

fn lone_config(dir: &std::path::Path, raft_addr: SocketAddr) -> anyhow::Result<NodeConfig> {
    let slot = Slot(0);
    Ok(NodeConfig {
        tls: None,
        slot,
        listen: std::net::Ipv4Addr::LOCALHOST.into(),
        client_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        raft_addr,
        peers: BTreeMap::from([(slot, raft_addr)]),
        client_peers: BTreeMap::new(),
        raft_key: RaftKey::from_hex(&"01".repeat(32))?,
        run_store_dir: None,
        retention: Vec::new(),
        storage: StorageOptions {
            name: SharedString::literal("test"),
            data_dir: SharedString::from(dir.to_string_lossy()),
        },
        consensus: crate::raft_config(slot),
        durability: Durability::Stable,
        join: false,
        split_keys: Vec::new(),
        snapshot_entries: 8192,
        snapshot_catch_up_entries: 0,
        auth: crate::ClientAuth::Open,
        sql_addr: None,
        snapshot_chunk_delay: Duration::ZERO,
        store: crate::config::StoreConfig::default(),
    })
}
