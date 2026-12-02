//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A follower that falls behind a compacted log catches up: it installs a
//! snapshot even when the transfer outlasts its election timeout, and once
//! installed it follows from the log while writes continue.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use axum::Router;
use basisdb_core::SharedString;
use basisdb_storage::StorageOptions;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio::task::AbortHandle;

use super::group::Group;
use super::{put_command, until};
use crate::RaftKey;
use crate::command::{KvApplyResult, KvCommand, KvState};
use crate::config::{NodeConfig, StoreConfig};
use crate::incarnation::{Durability, Slot};
use crate::range::Ranges;
use crate::runtime::RaftRuntime;
use crate::transport::raft_app;
use crate::v1::KvName;

const LATE: usize = 2;
// An install slower than the leader takes to apply the next 4 entries, as under load.
const INSTALL_DELAY: Duration = Duration::from_millis(100);
// The node default, which this test proves sufficient.
const CATCH_UP_ENTRIES: u64 = 5000;

/// Three nodes whose third stays unreachable until `launch`, so the other two
/// compact their logs past everything it lacks.
struct LateCluster {
    dir: tempfile::TempDir,
    runtimes: Vec<Arc<RaftRuntime>>,
    states: Vec<Arc<RwLock<KvState>>>,
    late: Option<(TcpListener, Router)>,
    tasks: Vec<AbortHandle>,
}

impl LateCluster {
    async fn start(
        snapshot_entries: u64,
        snapshot_catch_up_entries: u64,
        chunk_delay: Duration,
    ) -> Result<Self> {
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

        let mut cluster =
            Self { runtimes: Vec::new(), states: Vec::new(), late: None, tasks: Vec::new(), dir };
        for (id, listener) in listeners.into_iter().enumerate() {
            let slot = Slot(u32::try_from(id)?);
            let config = NodeConfig {
                slot,
                listen: Ipv4Addr::LOCALHOST.into(),
                client_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                raft_addr: listener.local_addr()?,
                peers: peers.clone(),
                client_peers: BTreeMap::new(),
                raft_key: key.clone(),
                run_store_dir: None,
                retention: Vec::new(),
                storage: StorageOptions {
                    name: SharedString::literal("test"),
                    data_dir: SharedString::from(
                        cluster.dir.path().join(id.to_string()).to_string_lossy(),
                    ),
                },
                consensus: crate::raft_config(slot),
                durability: Durability::Stable,
                join: false,
                split_keys: Vec::new(),
                snapshot_entries,
                snapshot_catch_up_entries,
                snapshot_chunk_delay: chunk_delay,
                store: StoreConfig::default(),
                auth: crate::ClientAuth::Open,
                sql_addr: None,
            };
            let (ranges, runtime, state) = Ranges::open_first(&config).await?;
            let app = raft_app(ranges);
            if id == LATE {
                cluster.late = Some((listener, app));
            } else {
                cluster
                    .tasks
                    .push(tokio::spawn(axum::serve(listener, app).into_future()).abort_handle());
                cluster.tasks.push(tokio::spawn(runtime.clone().run()).abort_handle());
            }
            cluster.runtimes.push(runtime);
            cluster.states.push(state);
        }
        Ok(cluster)
    }

    /// The two reachable nodes, which commit without the late one.
    fn group(&self) -> Group {
        Group::new(&self.runtimes, &[0, 1])
    }

    fn launch(&mut self) -> Result<()> {
        let (listener, app) =
            self.late.take().ok_or_else(|| anyhow!("the late node launched twice"))?;
        self.tasks.push(tokio::spawn(axum::serve(listener, app).into_future()).abort_handle());
        self.tasks.push(tokio::spawn(self.runtimes[LATE].clone().run()).abort_handle());
        Ok(())
    }

    /// Whether the late node holds the put that `generation` acknowledged.
    async fn late_holds(&self, generation: u64) -> Result<bool> {
        let name = KvName::new("test", "key")?;
        let record = self.states[LATE].read().await.record(&name).await?;
        Ok(record.is_some_and(|record| record.generation == generation))
    }
}

impl Drop for LateCluster {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn register(group: &Group) -> Result<u64> {
    match group.propose(KvCommand::RegisterSession).await? {
        KvApplyResult::RegisterSession(session) => Ok(session.client_id),
        _ => bail!("the session proposal returned the wrong result"),
    }
}

/// Puts `sequences` in order and returns the generation of the last.
async fn put_all(
    group: &Group,
    client_id: u64,
    sequences: impl IntoIterator<Item = u64>,
) -> Result<u64> {
    let mut last = None;
    for sequence in sequences {
        last = Some(group.propose(put_command(client_id, sequence, false)).await?);
    }
    match last {
        Some(KvApplyResult::Put(put)) => Ok(put.generation),
        _ => bail!("the last put returned no response"),
    }
}

/// Scenario: two of three nodes commit enough puts to compact their logs,
/// then the third starts empty and can only catch up from a snapshot whose
/// transfer stalls for 8 s, longer than the old snapshot deadline of 20
/// election timeouts. Witness: the late node applies the last put, which only
/// an installed snapshot gives it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_slow_snapshot_transfer_still_installs() -> Result<()> {
    let mut cluster = LateCluster::start(8, 0, Duration::from_secs(8)).await?;
    let group = cluster.group();
    let client_id = register(&group).await?;
    let last = put_all(&group, client_id, 1..=40).await?;

    cluster.launch()?;
    let installed = until(&[&cluster.runtimes[LATE]], || cluster.late_holds(last)).await;
    if installed.is_err() {
        bail!("late node never caught up; it is {}", cluster.runtimes[LATE].mode());
    }
    Ok(())
}

/// Scenario: the late node rejoins after 200 puts compacted the others' logs
/// every 4 entries, each snapshot takes 100 ms to arrive, and 800 more puts
/// arrive 5 ms apart while it catches up.
/// Witness: it applies the last put within 5 s of the writes stopping, having
/// installed at most one snapshot, so after that install it followed from the
/// log instead of chasing a new snapshot each time the leader compacted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invariant_lagging_follower_catches_up_from_the_log() -> Result<()> {
    let mut cluster = LateCluster::start(4, CATCH_UP_ENTRIES, INSTALL_DELAY).await?;
    let group = cluster.group();
    let client_id = register(&group).await?;
    put_all(&group, client_id, 1..=200).await?;

    cluster.launch()?;
    let mut last = 0;
    for sequence in 201..=1000 {
        last = put_all(&group, client_id, [sequence]).await?;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let caught_up = tokio::time::timeout(
        Duration::from_secs(5),
        until(&[&cluster.runtimes[LATE]], || cluster.late_holds(last)),
    )
    .await;
    let installs = cluster.states[LATE].read().await.snapshots_installed;
    if caught_up.is_err() {
        bail!("the late node did not catch up within 5 s, after {installs} snapshot installs");
    }
    if installs > 1 {
        bail!("the late node installed {installs} snapshots while following steady writes");
    }
    Ok(())
}
