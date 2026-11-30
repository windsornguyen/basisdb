//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};

use basisdb_core::SharedString;
use basisdb_proto::generated::basisdb::kv::v1::RegisterSessionResponse;
use basisdb_storage::StorageOptions;
use dedalus_raft::raft::{Payload, PreVoteResponse, VoteResponse};
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::RaftKey;
use crate::config::StoreConfig;
use crate::incarnation::{Durability, Slot};
use crate::range::Ranges;

use super::propose::lock_waiters;
use super::*;

/// The invariant: a waiter completes only for the entry it proposed. The
/// witness is a proposal made in term 1 whose index applied an entry from
/// term 2, as after a new leader overwrote it, which reports the proposal as
/// superseded instead of handing it the other entry's result.
#[tokio::test]
async fn invariant_log_overwrite_cannot_complete_a_different_proposal() {
    let (sender, receiver) = oneshot::channel();
    let pending = PendingProposal { id: 1, term: 1, sender };

    pending.complete(2, Ok(KvApplyResult::RegisterSession(RegisterSessionResponse::default())));

    assert!(receiver.await.unwrap().is_err());
}

#[test]
fn invariant_runtime_identity_is_unambiguous() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path());
    config.raft_addr.set_port(19_092);
    assert!(matches!(validate_config(&config), Err(RuntimeError::InvalidSelfPeer { .. })));

    let mut config = test_config(dir.path());
    config.peers.insert(Slot(1), config.raft_addr);
    assert!(matches!(validate_config(&config), Err(RuntimeError::DuplicatePeerAddress { .. })));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_cancelled_delivery_does_not_reapply_a_command() {
    let dir = tempfile::tempdir().unwrap();
    let config = test_config(dir.path());
    let (_, runtime, state) = Ranges::open_first(&config).await.unwrap();
    let driver = tokio::spawn(runtime.clone().run());
    timeout(Duration::from_secs(1), async {
        while runtime.mode().await != "leader" {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let state_guard = state.write().await;
    let proposing = tokio::spawn({
        let runtime = runtime.clone();
        async move { runtime.propose(KvCommand::RegisterSession).await }
    });
    timeout(Duration::from_secs(1), async {
        loop {
            if !runtime.waiters.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let waiters = runtime.waiters.clone();
    let (locked_sender, locked_receiver) = std::sync::mpsc::channel();
    let (release_sender, release_receiver) = std::sync::mpsc::channel();
    let lock_thread = std::thread::spawn(move || {
        let _guard = lock_waiters(&waiters);
        locked_sender.send(()).unwrap();
        release_receiver.recv_timeout(Duration::from_secs(1)).unwrap();
    });
    locked_receiver.recv_timeout(Duration::from_secs(1)).unwrap();
    drop(state_guard);
    let applied_guard = timeout(Duration::from_secs(1), state.read()).await.unwrap();

    proposing.abort();
    drop(applied_guard);
    release_sender.send(()).unwrap();
    lock_thread.join().unwrap();
    let _ = proposing.await;
    assert!(runtime.waiters.lock().unwrap().is_empty());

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
#[tokio::test]
async fn invariant_deposed_leader_fails_its_proposals_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path());
    config.peers.insert(Slot(1), SocketAddr::from((Ipv4Addr::LOCALHOST, 19_093)));
    let election_timeout = config.consensus.election_timeout.1;
    let (_, runtime, _) = Ranges::open_first(&config).await.unwrap();
    let flusher = tokio::spawn(runtime.clone().flush_proposals());
    let peer = MemberId::first(Slot(1)).node();
    let from_peer =
        |term, payload| Message { from: peer, to: runtime.member.node(), term, payload };

    runtime.tick(election_timeout).await.unwrap();
    let term = runtime.machine.lock().await.node.term();
    let granted = Payload::PreVoteResponse(PreVoteResponse { term, granted: true });
    runtime.step(from_peer(term, granted)).await.unwrap();
    let term = runtime.machine.lock().await.node.term();
    let granted = Payload::VoteResponse(VoteResponse { granted: true });
    runtime.step(from_peer(term, granted)).await.unwrap();
    assert_eq!("leader", runtime.mode().await);

    let proposing = tokio::spawn({
        let runtime = runtime.clone();
        async move { runtime.propose(KvCommand::RegisterSession).await }
    });
    timeout(Duration::from_secs(1), async {
        while runtime.waiters.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    runtime.tick(election_timeout).await.unwrap();
    assert_eq!("follower", runtime.mode().await);
    let Err(refused) = timeout(Duration::from_secs(1), proposing).await.unwrap().unwrap() else {
        panic!("a leader no peer acked committed a proposal");
    };
    assert_eq!(Some("leadership changed; retry"), refused.message.as_deref());
    flusher.abort();
}

fn test_config(path: &std::path::Path) -> NodeConfig {
    let slot = Slot(0);
    let raft_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 19_091));
    NodeConfig {
        slot,
        listen: std::net::Ipv4Addr::LOCALHOST.into(),
        client_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 19_090)),
        raft_addr,
        peers: BTreeMap::from([(slot, raft_addr)]),
        client_peers: BTreeMap::new(),
        raft_key: RaftKey::from_hex(&"01".repeat(32)).unwrap(),
        storage: StorageOptions {
            name: SharedString::literal("test"),
            data_dir: SharedString::from(path.to_string_lossy()),
        },
        consensus: crate::raft_config(slot),
        durability: Durability::Stable,
        join: false,
        split_keys: Vec::new(),
        snapshot_entries: 8192,
        auth: crate::ClientAuth::Open,
        sql_addr: None,
        snapshot_chunk_delay: Duration::ZERO,
        store: StoreConfig::default(),
    }
}
