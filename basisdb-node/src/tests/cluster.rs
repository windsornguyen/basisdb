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

use crate::RaftKey;
use crate::command::KvState;
use crate::config::{NodeConfig, StoreConfig};
use crate::incarnation::{Durability, Slot};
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

    pub(super) async fn start_with(
        dir: &std::path::Path,
        snapshot_entries: u64,
        store: StoreConfig,
        late: &[usize],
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
            let state = Arc::new(RwLock::new(KvState::new()));
            let config = NodeConfig {
                slot,
                client_addr: client.local_addr()?,
                raft_addr: raft.local_addr()?,
                peers: peers.clone(),
                client_peers: client_peers.clone(),
                raft_key: key.clone(),
                storage: StorageOptions {
                    name: SharedString::literal("test"),
                    data_dir: SharedString::from(dir.join(id.to_string()).to_string_lossy()),
                },
                consensus: crate::raft_config(slot),
                durability: Durability::Stable,
                join: false,
                snapshot_entries,
                auth: crate::ClientAuth::Open,
                sql_addr: None,
                snapshot_chunk_delay: Duration::ZERO,
                store,
            };
            let runtime = Arc::new(RaftRuntime::open(config.clone(), state.clone()).await?);
            cluster.apis.push(Arc::new(KvApi::new(state.clone(), runtime.clone())));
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
        let runtime = self.runtimes[node].clone();
        self.tasks[node] = vec![
            tokio::spawn(axum::serve(raft, raft_app(runtime.clone())).into_future()).abort_handle(),
            tokio::spawn(axum::serve(client, kv_app(self.apis[node].clone())).into_future())
                .abort_handle(),
            tokio::spawn(runtime.run()).abort_handle(),
        ];
        Ok(())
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
