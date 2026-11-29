//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};

use basisdb_core::SharedString;
use basisdb_proto::generated::basisdb::kv::v1::RegisterSessionResponse;
use basisdb_storage::StorageOptions;
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::RaftKey;
use crate::config::StoreConfig;
use crate::incarnation::{Durability, Slot};

use super::*;

#[tokio::test]
async fn invariant_log_overwrite_cannot_complete_a_different_proposal() {
    let (sender, receiver) = oneshot::channel();
    let pending = PendingProposal { id: 1, command: b"original".to_vec(), sender };

    pending.complete(
        &Command(b"replacement".to_vec()),
        Ok(KvApplyResult::RegisterSession(RegisterSessionResponse::default())),
    );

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
    let state = Arc::new(RwLock::new(KvState::new()));
    let runtime = Arc::new(RaftRuntime::open(config, state.clone()).await.unwrap());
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

fn test_config(path: &std::path::Path) -> NodeConfig {
    let slot = Slot(0);
    let raft_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 19_091));
    NodeConfig {
        slot,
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
        snapshot_entries: 8192,
        auth: crate::ClientAuth::Open,
        sql_addr: None,
        snapshot_chunk_delay: Duration::ZERO,
        store: StoreConfig::default(),
    }
}
