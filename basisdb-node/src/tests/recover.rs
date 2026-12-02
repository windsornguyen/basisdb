//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! `bdb recover --force-new-cluster` on the one survivor of a lost quorum.

use std::sync::Arc;

use anyhow::{Result, anyhow};
use futures_util::TryStreamExt;
use object_store::memory::InMemory;
use object_store::{ObjectStore, ObjectStoreExt};

use super::incarnation::{Running, data_dir, rollback_configs, wait_for_mode, wait_for_voters};
use super::{
    put_command, registered_session, wait_for_cluster_leader, wait_for_replicated_key,
    wait_for_runtime_leader,
};
use crate::incarnation::{Durability, MemberId, Slot};
use crate::recover::force_new_cluster;
use crate::token::{AdminToken, ClientAuth, TokenDigest};
use crate::v1::KvName;

const CLIENT: &str = "client-token";
const ADMIN: &str = "admin-token";

/// Scenario: a three-node rollback-mode cluster commits a write, then two
/// nodes crash and the survivor's own restart cannot prove its state, so it
/// retires it to `stale-1` and waits on a quorum that is gone. Witness: after
/// a recover the survivor serves the committed write alone as incarnation 3,
/// and the crashed nodes rejoin through token-checked `Rejoin` calls as
/// incarnation 2, leaving three voters.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_recover_restarts_a_cluster_from_one_survivor() -> Result<()> {
    recover_cluster(None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn encrypted_recovery_preserves_incarnations_and_rejoins_peers() -> Result<()> {
    recover_cluster(Some(basisdb_crypto::ClusterKey::from_bytes(&[7; 32])?)).await
}

async fn recover_cluster(key: Option<basisdb_crypto::ClusterKey>) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let counters = Arc::new(InMemory::new());
    let (mut configs, sockets) = rollback_configs(dir.path(), &counters, 3)?;
    for config in &mut configs {
        config.encryption = key.clone();
        config.auth = ClientAuth::Token {
            client: TokenDigest::of(CLIENT.as_bytes()),
            admin: TokenDigest::of(ADMIN.as_bytes()),
        };
        if let Durability::Rollback(rollback) = &mut config.durability {
            rollback.admin_token = Some(AdminToken::new(ADMIN)?);
        }
    }
    let mut nodes = Vec::new();
    for (config, sockets) in configs.iter().zip(&sockets) {
        nodes.push(Some(Running::boot(config.clone(), sockets).await?));
    }
    let runtimes = nodes.iter().flatten().map(|node| node.runtime.clone()).collect::<Vec<_>>();
    let survivor = wait_for_cluster_leader(&runtimes, &[0, 1, 2]).await?;
    let client_id = registered_session(&runtimes[survivor]).await?;
    runtimes[survivor].propose(put_command(client_id, 1, false)).await?;
    let states = nodes.iter().flatten().map(|node| node.state.clone()).collect::<Vec<_>>();
    wait_for_replicated_key(&runtimes, &states).await?;
    drop((runtimes, states));

    let crashed = (0..3).filter(|node| *node != survivor).collect::<Vec<_>>();
    for node in &crashed {
        crash(take(&mut nodes, *node)?).await?;
    }
    let alone = take(&mut nodes, survivor)?;
    assert!(alone.runtime.read_index().await.is_err(), "one of three nodes served a read");
    crash(alone).await?;
    let restarted = Running::boot(configs[survivor].clone(), &sockets[survivor]).await?;
    wait_for_mode(&restarted.runtime, "quorum lost").await?;
    crash(restarted).await?;

    let slot = Slot(u32::try_from(survivor)?);
    let recovered = force_new_cluster(&configs[survivor]).await?.remove(0);
    assert_eq!(MemberId::new(slot, 3), recovered.member);
    assert_eq!(data_dir(&configs[survivor]).join("stale-1"), recovered.from);

    let leader = Running::boot(configs[survivor].clone(), &sockets[survivor]).await?;
    assert_eq!(recovered.member, leader.runtime.member());
    wait_for_runtime_leader(&leader.runtime).await?;
    leader.runtime.read_index().await?;
    assert!(leader.state.read().await.record(&KvName::new("test", "key")?).await?.is_some());
    let mut rejoined = Vec::new();
    for node in &crashed {
        rejoined.push(Running::boot(configs[*node].clone(), &sockets[*node]).await?);
    }
    let mut voters = vec![recovered.member.node(); 3];
    for node in &crashed {
        voters[*node] = MemberId::new(Slot(u32::try_from(*node)?), 2).node();
    }
    wait_for_voters(&leader.runtime, &voters).await?;
    for node in rejoined {
        drop(node.stop().await?);
    }
    drop(leader.stop().await?);
    if key.is_some() {
        for meta in counters.list(None).try_collect::<Vec<_>>().await? {
            let bytes = counters.get(&meta.location).await?.bytes().await?;
            assert!(bytes.starts_with(b"BDBCRYPT"));
        }
    }
    Ok(())
}

/// Crash `node` and wait until no peer stream still holds its runtime, whose
/// WAL lock the next boot or the recover then takes.
async fn crash(node: Running) -> Result<()> {
    node.runtime.crash();
    drop(node.stop().await?);
    Ok(())
}

fn take(nodes: &mut [Option<Running>], node: usize) -> Result<Running> {
    nodes[node].take().ok_or_else(|| anyhow!("node {node} is not running"))
}
