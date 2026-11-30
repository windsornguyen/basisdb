//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A follower that needs a snapshot installs it even when the transfer
//! outlasts the follower's election timeout and the leader's old six-second
//! snapshot deadline.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use basisdb_core::SharedString;
use basisdb_storage::StorageOptions;
use tokio::net::TcpListener;

use super::{not_leader, outcome_unknown, put_command, wait_for_cluster_leader};
use crate::RaftKey;
use crate::command::{KvApplyResult, KvCommand};
use crate::config::{NodeConfig, StoreConfig};
use crate::incarnation::{Durability, Slot};
use crate::range::Ranges;
use crate::runtime::RaftRuntime;
use crate::transport::raft_app;
use crate::v1::KvName;

const PUTS: u64 = 40;
const SNAPSHOT_ENTRIES: u64 = 8;
// Longer than the old snapshot deadline (20 election timeouts of 300 ticks at 1 ms).
const CHUNK_DELAY: Duration = Duration::from_secs(8);
const INSTALL_DEADLINE: Duration = Duration::from_secs(40);

/// Scenario: two of three nodes commit enough puts to compact their logs,
/// then the third starts empty and can only catch up from a snapshot whose
/// transfer stalls for `CHUNK_DELAY`. Witness: the late node applies the
/// last put within `INSTALL_DEADLINE`, which only an installed snapshot gives it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_slow_snapshot_transfer_still_installs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut listeners = Vec::new();
    for _ in 0..3 {
        listeners.push(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    }
    let peers = listeners
        .iter()
        .enumerate()
        .map(|(id, listener)| Ok((Slot(u32::try_from(id)?), listener.local_addr()?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let key = RaftKey::from_hex(&"01".repeat(32))?;
    let config = |id: usize, raft_addr: SocketAddr| -> Result<NodeConfig> {
        let slot = Slot(u32::try_from(id)?);
        Ok(NodeConfig {
            slot,
            listen: std::net::Ipv4Addr::LOCALHOST.into(),
            client_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            raft_addr,
            peers: peers.clone(),
            client_peers: BTreeMap::new(),
            raft_key: key.clone(),
            storage: StorageOptions {
                name: SharedString::literal("test"),
                data_dir: SharedString::from(dir.path().join(id.to_string()).to_string_lossy()),
            },
            consensus: crate::raft_config(slot),
            durability: Durability::Stable,
            join: false,
            split_keys: Vec::new(),
            snapshot_entries: SNAPSHOT_ENTRIES,
            snapshot_chunk_delay: CHUNK_DELAY,
            store: StoreConfig::default(),
            auth: crate::ClientAuth::Open,
            sql_addr: None,
        })
    };

    let mut states = Vec::new();
    let mut runtimes = Vec::new();
    let mut nodes = Vec::new();
    for listener in &listeners {
        let id = runtimes.len();
        let (ranges, runtime, state) =
            Ranges::open_first(&config(id, listener.local_addr()?)?).await?;
        states.push(state);
        runtimes.push(runtime);
        nodes.push(ranges);
    }
    // Node 2 stays unreachable until the others have compacted past everything it lacks.
    let mut servers = Vec::new();
    let mut drivers = Vec::new();
    let mut late = None;
    for (id, listener) in listeners.into_iter().enumerate() {
        let app = raft_app(nodes[id].clone());
        if id == 2 {
            late = Some((listener, app));
        } else {
            servers.push(tokio::spawn(axum::serve(listener, app).into_future()));
            drivers.push(tokio::spawn(runtimes[id].clone().run()));
        }
    }

    let KvApplyResult::RegisterSession(session) =
        propose_on_leader(&runtimes, KvCommand::RegisterSession).await?
    else {
        bail!("the session proposal returned the wrong result");
    };
    let client_id = session.client_id;
    let mut last = None;
    for sequence in 1..=PUTS {
        let put = put_command(client_id, sequence, false);
        last = Some(propose_on_leader(&runtimes, put).await?);
    }
    let Some(KvApplyResult::Put(last)) = last else { bail!("the last put returned no response") };
    let (listener, app) = late.ok_or_else(|| anyhow::anyhow!("node 2 has no listener"))?;
    servers.push(tokio::spawn(axum::serve(listener, app).into_future()));
    drivers.push(tokio::spawn(runtimes[2].clone().run()));

    let name = KvName::new("test", "key")?;
    let started = tokio::time::Instant::now();
    let installed = loop {
        let generation = states[2].read().await.record(&name)?.map(|record| record.generation);
        if generation == Some(last.generation) {
            break true;
        }
        if started.elapsed() > INSTALL_DEADLINE {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let late_mode = runtimes[2].mode().await;
    for task in drivers {
        task.abort();
    }
    for task in servers {
        task.abort();
    }
    if !installed {
        bail!("late node never caught up within {INSTALL_DEADLINE:?}; it is {late_mode}");
    }
    Ok(())
}

/// Propose `command` on the leader of nodes 0 and 1, again on each new leader
/// while the outcome is unknown. A put resent with its sequence applies once (§6.3).
async fn propose_on_leader(
    runtimes: &[Arc<RaftRuntime>],
    command: KvCommand,
) -> Result<KvApplyResult> {
    for _ in 0..20 {
        let leader = wait_for_cluster_leader(runtimes, &[0, 1]).await?;
        match runtimes[leader].propose(command.clone()).await {
            Ok(result) => return Ok(result),
            Err(error) if not_leader(&error) || outcome_unknown(&error) => {}
            Err(error) => return Err(error.into()),
        }
    }
    bail!("the leader kept moving")
}
