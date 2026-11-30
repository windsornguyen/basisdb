//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Three nodes on loopback for integration tests.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use basisdb_core::SharedString;
use basisdb_storage::StorageOptions;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio::task::AbortHandle;

use super::group::Group;
use crate::RaftKey;
use crate::command::KvState;
use crate::config::{NodeConfig, StoreConfig};
use crate::incarnation::{Durability, Slot};
use crate::range::Ranges;
use crate::runtime::RaftRuntime;
use crate::service::{KvApi, kv_app};
use crate::transport::raft_app;

/// Three nodes on loopback, each serving its Raft and client APIs until
/// killed or dropped. A late node is opened but stays unreachable until
/// `launch`.
pub(super) struct Cluster {
    pub(super) configs: Vec<NodeConfig>,
    pub(super) states: Vec<Arc<RwLock<KvState>>>,
    pub(super) runtimes: Vec<Arc<RaftRuntime>>,
    pub(super) apis: Vec<Arc<KvApi>>,
    tasks: Vec<Vec<AbortHandle>>,
    /// The Raft and client listeners of nodes not launched yet.
    held: Vec<Option<(TcpListener, TcpListener)>>,
}

impl Cluster {
    pub(super) async fn start(dir: &std::path::Path, snapshot_entries: u64) -> Result<Self> {
        Self::start_with(dir, snapshot_entries, StoreConfig::default(), &[]).await
    }

    /// Three nodes with custom Raft election and heartbeat intervals in ticks.
    pub(super) async fn start_with_timing(
        dir: &std::path::Path,
        snapshot_entries: u64,
        election_timeout: (u64, u64),
        heartbeat_interval: u64,
    ) -> Result<Self> {
        Self::open(
            dir,
            snapshot_entries,
            StoreConfig::default(),
            &[],
            &[],
            Some((election_timeout, heartbeat_interval)),
        )
        .await
    }

    pub(super) async fn start_with(
        dir: &std::path::Path,
        snapshot_entries: u64,
        store: StoreConfig,
        late: &[usize],
    ) -> Result<Self> {
        Self::open(dir, snapshot_entries, store, late, &[], None).await
    }

    /// Three nodes whose keyspace is cut into ranges at `split_keys`.
    pub(super) async fn start_split(dir: &std::path::Path, split_keys: &[&str]) -> Result<Self> {
        Self::open(dir, 8192, StoreConfig::default(), &[], split_keys, None).await
    }

    async fn open(
        dir: &std::path::Path,
        snapshot_entries: u64,
        store: StoreConfig,
        late: &[usize],
        split_keys: &[&str],
        timing: Option<((u64, u64), u64)>,
    ) -> Result<Self> {
        let mut listeners = Vec::new();
        for _ in 0..3 {
            let raft = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let client = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            listeners.push((raft, client));
        }
        let peers = listeners
            .iter()
            .enumerate()
            .map(|(id, (raft, _))| Ok((Slot(u32::try_from(id)?), raft.local_addr()?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let client_peers = listeners
            .iter()
            .enumerate()
            .map(|(id, (_, client))| Ok((Slot(u32::try_from(id)?), client.local_addr()?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let key = RaftKey::from_hex(&"01".repeat(32))?;
        let mut cluster = Self {
            configs: Vec::new(),
            states: Vec::new(),
            runtimes: Vec::new(),
            apis: Vec::new(),
            tasks: Vec::new(),
            held: Vec::new(),
        };
        for (id, (raft, client)) in listeners.into_iter().enumerate() {
            let slot = Slot(u32::try_from(id)?);
            let mut consensus = crate::raft_config(slot);
            if let Some((election_timeout, heartbeat_interval)) = timing {
                consensus.election_timeout = election_timeout;
                consensus.heartbeat_interval = heartbeat_interval;
            }
            let config = NodeConfig {
                slot,
                listen: std::net::Ipv4Addr::LOCALHOST.into(),
                client_addr: client.local_addr()?,
                raft_addr: raft.local_addr()?,
                peers: peers.clone(),
                client_peers: client_peers.clone(),
                raft_key: key.clone(),
                storage: StorageOptions {
                    name: SharedString::literal("test"),
                    data_dir: SharedString::from(dir.join(id.to_string()).to_string_lossy()),
                },
                consensus,
                durability: Durability::Stable,
                join: false,
                split_keys: split_keys.iter().map(|key| key.as_bytes().to_vec()).collect(),
                snapshot_entries,
                auth: crate::ClientAuth::Open,
                sql_addr: None,
                snapshot_chunk_delay: Duration::ZERO,
                store,
            };
            let (ranges, runtime, state) = Ranges::open_first(&config).await?;
            cluster.apis.push(Arc::new(KvApi::new(ranges)));
            cluster.configs.push(config);
            cluster.states.push(state);
            cluster.runtimes.push(runtime);
            cluster.tasks.push(Vec::new());
            cluster.held.push(Some((raft, client)));
        }
        for node in (0..3).filter(|node| !late.contains(node)) {
            cluster.launch(node)?;
        }
        Ok(cluster)
    }

    /// Serve a node opened at `start_with` but held back until now.
    pub(super) fn launch(&mut self, node: usize) -> Result<()> {
        let (raft, client) = self.held[node].take().context("the node was launched already")?;
        let ranges = self.apis[node].ranges.clone();
        let mut tasks = vec![
            tokio::spawn(axum::serve(raft, raft_app(ranges.clone())).into_future()).abort_handle(),
            tokio::spawn(axum::serve(client, kv_app(self.apis[node].clone())).into_future())
                .abort_handle(),
        ];
        tasks.extend(
            ranges.iter().map(|range| tokio::spawn(range.runtime.clone().run()).abort_handle()),
        );
        self.tasks[node] = tasks;
        Ok(())
    }

    /// `nodes` as one Raft group, reached through whichever of them leads.
    pub(super) fn group(&self, nodes: &[usize]) -> Group {
        Group::new(&self.runtimes, nodes)
    }

    pub(super) fn kill(&self, node: usize) {
        for task in &self.tasks[node] {
            task.abort();
        }
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        for node in 0..self.tasks.len() {
            self.kill(node);
        }
    }
}
