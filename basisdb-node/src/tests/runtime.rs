//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use basisdb_core::SharedString;
use basisdb_proto::generated::basisdb::kv::v1::{
    ProposalPending, RegisterSessionResponse, TxnRequest,
};
use basisdb_storage::StorageOptions;
use basisdb_wal::{Corruption, Lsn, RecordKind, Wal, WalError, WalOptions};
use buffa::Message as _;
use connectrpc::ErrorCode;
use dedalus_raft::raft::{Payload, PreVoteResponse, VoteResponse};
use fs_err::OpenOptions;
use rustix::io::Errno;

use dedalus_raft::raft::Message;

use super::versioned::{put, range};
use super::{WAIT_LIMIT, wait_for_runtime_leader};
use crate::RaftKey;
use crate::command::{KvApplyResult, KvCommand};
use crate::config::{ConfigError, NodeConfig, StoreConfig};
use crate::incarnation::{Durability, MemberId, Slot};
use crate::range::{RangeError, RangeId, Ranges};
use crate::runtime::{Refusal, RuntimeError, answer};
use crate::service::KvApi;
use crate::store::{StoreError, WalFault, find_wal_entry};

/// The invariant: a waiter completes only for the entry it proposed. The witness is a proposal
/// made in term 1 whose index applied an entry from term 2, as after a new leader overwrote it,
/// which reports the proposal as superseded instead of handing it the other entry's result.
#[test]
fn invariant_log_overwrite_cannot_complete_a_different_proposal() {
    let applied = Ok(KvApplyResult::RegisterSession(RegisterSessionResponse::default()));
    assert!(matches!(answer(1, 2, applied), Err(Refusal::Superseded)));
}

/// The invariant: a runtime has one identity and one Ready loop. The witness is a config whose
/// peers miss this node's own Raft address, one that names an address twice, and a second start
/// of a running runtime, each refused at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_runtime_identity_is_unambiguous() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path());
    config.raft_addr.set_port(19_092);
    assert!(matches!(config.validate(), Err(ConfigError::InvalidSelfPeer { .. })));

    let mut config = test_config(dir.path());
    config.peers.insert(Slot(1), config.raft_addr);
    assert!(matches!(config.validate(), Err(ConfigError::DuplicatePeerAddress { .. })));

    let (_, runtime, _) = Ranges::open_first(&test_config(dir.path())).await.unwrap();
    let driver = tokio::spawn(runtime.clone().run());
    runtime.status().wait_for(|status| status.role == "leader").await.unwrap();
    assert!(matches!(runtime.clone().run().await, Err(RuntimeError::AlreadyRunning)));
    runtime.stop();
    driver.await.unwrap().unwrap();
}

/// The invariant: a proposal whose caller gives up still applies once. The witness holds the
/// state's write lock so the applier blocks on the first session's entry, abandons that proposal,
/// releases the lock, and sees the next session take client id 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "the test holds the state lock to stall the applier"
)]
async fn invariant_cancelled_delivery_does_not_reapply_a_command() {
    let dir = tempfile::tempdir().unwrap();
    let config = test_config(dir.path());
    let (_, runtime, state) = Ranges::open_first(&config).await.unwrap();
    let driver = tokio::spawn(runtime.clone().run());
    let mut status = runtime.status();
    let before = status.wait_for(|status| status.role == "leader").await.unwrap().commit;

    let state_guard = state.write().await;
    let proposing = tokio::spawn({
        let runtime = runtime.clone();
        async move { runtime.propose(KvCommand::RegisterSession).await }
    });
    status.wait_for(|status| status.commit > before).await.unwrap();
    proposing.abort();
    let _ = proposing.await;
    drop(state_guard);

    let result = runtime.propose(KvCommand::RegisterSession).await.unwrap();
    let KvApplyResult::RegisterSession(response) = result else {
        panic!("session proposal returned the wrong result");
    };
    assert_eq!(2, response.client_id);
    driver.abort();
}

/// The invariant: a leader that steps down fails its pending proposals at
/// once with a retryable error, rather than leaving them to wait out
/// `PROPOSAL_TIMEOUT` for an index it can no longer commit. The witness is a
/// two-voter leader, elected by votes stepped by hand, whose proposal is
/// refused once check-quorum deposes it, with no peer ever acking.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_deposed_leader_fails_its_proposals_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path());
    config.peers.insert(Slot(1), SocketAddr::from((Ipv4Addr::LOCALHOST, 19_093)));
    let (_, runtime, _) = Ranges::open_first(&config).await.unwrap();
    let driver = tokio::spawn(runtime.clone().run());
    let peer = MemberId::first(Slot(1)).node();
    let from_peer =
        |term, payload| Message { from: peer, to: runtime.member().node(), term, payload };
    let mut status = runtime.status();

    let term = status.wait_for(|status| status.role == "precandidate").await.unwrap().term;
    let granted = Payload::PreVoteResponse(PreVoteResponse { term, granted: true });
    runtime.step(from_peer(term, granted)).unwrap();
    let term = status.wait_for(|status| status.role == "candidate").await.unwrap().term;
    runtime.step(from_peer(term, Payload::VoteResponse(VoteResponse { granted: true }))).unwrap();
    status.wait_for(|status| status.role == "leader").await.unwrap();

    let Err(refused) = runtime.propose(KvCommand::RegisterSession).await else {
        panic!("a leader no peer acked committed a proposal");
    };
    assert_eq!(ErrorCode::Unavailable, refused.code);
    assert_eq!(Some("leadership changed; retry"), refused.message.as_deref());
    let detail = refused
        .details
        .iter()
        .find(|detail| detail.type_url.ends_with("basisdb.kv.v1.ProposalPending"))
        .expect("deposed leader refusal must carry a ProposalPending detail");
    let raw = detail
        .value
        .as_deref()
        .expect("ProposalPending detail carries value")
        .trim_end_matches('=');
    let pending =
        ProposalPending::decode_from_slice(&STANDARD_NO_PAD.decode(raw).unwrap()).unwrap();
    assert_eq!(term, pending.term);
    assert!(pending.index >= 2, "expected index >= 2, got {}", pending.index);
    assert_eq!(1, pending.range_id);
    driver.abort();
}

/// A write whose WAL sync fails is refused as unavailable, and a restart keeps earlier writes.
/// A single replica witnesses this by acknowledging one put before the next sync returns EIO.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_wal_sync_failure_preserves_acknowledged_writes() -> Result<()> {
    assert_wal_failure_preserves_acknowledged_write(WalFault::Sync, Errno::IO).await
}

/// A disk that fills during append refuses the write as unavailable and keeps every synced put.
/// A single replica witnesses this by acknowledging one put before the next append returns ENOSPC.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_wal_disk_full_preserves_acknowledged_writes() -> Result<()> {
    assert_wal_failure_preserves_acknowledged_write(WalFault::Append, Errno::NOSPC).await
}

async fn assert_wal_failure_preserves_acknowledged_write(
    fault: fn(WalError) -> WalFault,
    errno: Errno,
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = test_config(dir.path());
    let (ranges, runtime, _) = Ranges::open_first(&config).await?;
    let faults = runtime.install_wal_faults().context("the WAL writer has already started")?;
    let api = KvApi::new(ranges);
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;
    acknowledge_put(&api).await?;

    faults.send(fault(WalError::Io { path: runtime.config().raft_dir(), source: errno.into() }))?;
    let pending = TxnRequest { success: vec![put(b"pending", b"second")], ..Default::default() };
    let error = api.txn_apply(pending).await.expect_err("a WAL failure cannot acknowledge a put");
    assert_eq!(error.code, ErrorCode::Unavailable);
    let stopped = tokio::time::timeout(WAIT_LIMIT, driver).await??;
    assert!(
        matches!(stopped, Err(RuntimeError::Store(StoreError::Wal(WalError::Io { source, .. })))
        if source.raw_os_error() == Some(errno.raw_os_error()))
    );
    tokio::time::timeout(WAIT_LIMIT, runtime.ended()).await?;
    // A write to a stopped range never reaches a log, so it returns unavailable without ProposalPending.
    let stopped_error = api
        .txn_apply(TxnRequest { success: vec![put(b"after-stop", b"never")], ..Default::default() })
        .await
        .expect_err("a stopped range cannot accept writes");
    assert_eq!(stopped_error.code, ErrorCode::Unavailable);
    assert!(
        !stopped_error
            .details
            .iter()
            .any(|detail| detail.type_url.ends_with("basisdb.kv.v1.ProposalPending")),
        "a write rejected by a stopped range must not carry ProposalPending: {stopped_error:?}"
    );
    assert_restarted_read(&config).await
}

/// Restart keeps the acknowledged prefix when a crash cuts an unsynced record short.
/// A single replica witnesses this with a partial header after its last acknowledged put.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_node_restarts_after_torn_wal_tail() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = test_config(dir.path());
    stop_after_acknowledged_put(&config).await?;

    let wal_dir = config.for_range(RangeId(1)).raft_dir();
    let mut wal = Wal::open(&wal_dir, WalOptions::default())?;
    let tail = wal.append(RecordKind::new(1)?, b"unfinished")?;
    drop(wal);
    let segment = OpenOptions::new().write(true).open(wal_segment(&wal_dir, tail))?;
    segment.set_len(tail.offset + 1)?;
    segment.sync_all()?;
    drop(segment);

    assert_restarted_read(&config).await
}

/// A node refuses to reopen when a bit flip damages a synced record's header.
/// A single replica witnesses this by flipping one bit in the record for its acknowledged put.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_node_refuses_corruption_of_acknowledged_wal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = test_config(dir.path());
    let revision = stop_after_acknowledged_put(&config).await?;

    let wal_dir = config.for_range(RangeId(1)).raft_dir();
    let wal = Wal::open(&wal_dir, WalOptions::default())?;
    let target =
        find_wal_entry(&wal, revision)?.context("the WAL contains the acknowledged put")?;
    drop(wal);
    let segment = OpenOptions::new().read(true).write(true).open(wal_segment(&wal_dir, target))?;
    let mut magic = [0];
    segment.file().read_exact_at(&mut magic, target.offset)?;
    magic[0] ^= 1;
    segment.file().write_all_at(&magic, target.offset)?;
    segment.sync_all()?;
    drop(segment);

    let result = Ranges::open_first(&config).await;
    assert!(matches!(
        result,
        Err(RangeError::Runtime(RuntimeError::Store(StoreError::Wal(WalError::CorruptRecord {
            lsn,
            reason: Corruption::BadMagic { .. },
        })))) if lsn == target
    ));
    Ok(())
}

fn wal_segment(dir: &Path, lsn: Lsn) -> PathBuf {
    dir.join(format!("{:020}.wal", lsn.segment_id))
}

async fn acknowledge_put(api: &KvApi) -> Result<u64> {
    let acknowledged =
        TxnRequest { success: vec![put(b"durable", b"first")], ..Default::default() };
    let written = api.txn_apply(acknowledged).await?;
    assert!(written.succeeded);
    Ok(written.revision)
}

async fn stop_after_acknowledged_put(config: &NodeConfig) -> Result<u64> {
    let (ranges, runtime, _) = Ranges::open_first(config).await?;
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;
    let revision = acknowledge_put(&KvApi::new(ranges)).await?;
    runtime.stop();
    tokio::time::timeout(WAIT_LIMIT, driver).await???;
    tokio::time::timeout(WAIT_LIMIT, runtime.ended()).await?;
    Ok(revision)
}

async fn assert_restarted_read(config: &NodeConfig) -> Result<()> {
    let (ranges, recovered, _) = Ranges::open_first(config).await?;
    let driver = tokio::spawn(recovered.clone().run());
    wait_for_runtime_leader(&recovered).await?;
    let read = KvApi::new(ranges).range_at(range(b"durable", b"", 0)).await?;
    assert_eq!(read.kvs.len(), 1);
    assert_eq!(read.kvs[0].value, b"first");
    recovered.stop();
    tokio::time::timeout(WAIT_LIMIT, driver).await???;
    Ok(())
}

fn test_config(path: &std::path::Path) -> NodeConfig {
    let slot = Slot(0);
    let raft_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 19_091));
    NodeConfig {
        tls: None,
        slot,
        listen: std::net::Ipv4Addr::LOCALHOST.into(),
        client_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 19_090)),
        raft_addr,
        peers: BTreeMap::from([(slot, raft_addr)]),
        client_peers: BTreeMap::new(),
        raft_key: RaftKey::from_hex(&"01".repeat(32)).unwrap(),
        run_store_dir: None,
        retention: Vec::new(),
        storage: StorageOptions {
            name: SharedString::literal("test"),
            data_dir: SharedString::from(path.to_string_lossy()),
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
        store: StoreConfig::default(),
    }
}
