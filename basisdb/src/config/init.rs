//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! `bdb init`: the configs of a new cluster, one per node, and the tokens its
//! callers present. Each config is the schema `bdb start` reads, written by
//! serializing it and checked by parsing it back.

use std::fs::DirBuilder;
use std::net::IpAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use basisdb_core::fs;
use miette::{Context, IntoDiagnostic, Result};
use serde::Serialize;

use super::{
    AuthSection, ClusterSection, ConfigFile, ConsensusSection, DEFAULT_SNAPSHOT_CATCH_UP_ENTRIES,
    DEFAULT_SNAPSHOT_ENTRIES, Disk, DurabilitySection, NodeSection, PeerSection, StorageSection,
    TestingSection, default_max_store_bytes, default_retain_versions, parse_node_config,
};

/// The tokens file holds secrets, so only its owner may read the directory.
const SECRET_DIR_MODE: u32 = 0o700;

/// A cluster to write configs for.
pub(crate) struct NewCluster {
    /// Names the cluster's incarnation counters in rollback mode.
    pub(crate) name: String,
    /// The address each node is reached at, numbered from 1 in this order.
    pub(crate) hosts: Vec<IpAddr>,
    /// The address every node binds, when it is not the node's own host.
    pub(crate) listen: Option<IpAddr>,
    pub(crate) data_dir: String,
    /// The ports every node serves on, since each runs on a machine of its own.
    pub(crate) client_port: u16,
    pub(crate) raft_port: u16,
    /// Rollback durability's counter store; stable durability when absent.
    pub(crate) incarnation_store: Option<String>,
}

#[derive(Serialize)]
struct Tokens {
    client_token: String,
    admin_token: String,
}

/// Write `node-<id>.toml` for each host and `tokens.toml` with the client and
/// admin tokens into `out`, which must not exist, so no secret is ever
/// overwritten. Returns the paths written.
pub(crate) fn write_cluster(cluster: &NewCluster, out: &Path) -> Result<Vec<PathBuf>> {
    if cluster.hosts.is_empty() {
        return Err(miette::miette!("a cluster needs at least one --host"));
    }
    let (raft_key, _) = basisdb_node::new_token().into_diagnostic()?;
    let (client_token, client_digest) = basisdb_node::new_token().into_diagnostic()?;
    let (admin_token, admin_digest) = basisdb_node::new_token().into_diagnostic()?;
    DirBuilder::new()
        .mode(SECRET_DIR_MODE)
        .create(out)
        .into_diagnostic()
        .with_context(|| format!("creating `{}`, which must not exist yet", out.display()))?;

    let ids = 1..=cluster.hosts.len() as u64;
    let peers: Vec<PeerSection> = ids
        .clone()
        .zip(&cluster.hosts)
        .map(|(id, host)| PeerSection {
            id,
            host: host.to_string(),
            raft_port: cluster.raft_port,
            client_port: cluster.client_port,
        })
        .collect();
    let rollback = cluster.incarnation_store.is_some();
    let mut written = Vec::new();
    for (id, host) in ids.zip(&cluster.hosts) {
        let file = ConfigFile {
            tls: None,
            node: NodeSection {
                id,
                host: host.to_string(),
                listen: cluster.listen,
                client_port: cluster.client_port,
                raft_port: cluster.raft_port,
                sql_port: None,
            },
            storage: StorageSection {
                data_dir: cluster.data_dir.clone(),
                run_store_dir: None,
                prefix_retention: Vec::new(),
                snapshot_entries: DEFAULT_SNAPSHOT_ENTRIES,
                snapshot_catch_up_entries: DEFAULT_SNAPSHOT_CATCH_UP_ENTRIES,
                max_store_bytes: default_max_store_bytes(),
                retain_versions: default_retain_versions(),
            },
            testing: TestingSection::default(),
            cluster: ClusterSection {
                name: Some(cluster.name.clone()),
                raft_key: raft_key.clone(),
                peers: peers.iter().map(PeerSection::clone).collect(),
                join: false,
                split_keys: Vec::new(),
            },
            consensus: ConsensusSection::default(),
            durability: DurabilitySection {
                disk: Some(if rollback { Disk::Rollback } else { Disk::Stable }),
                incarnation_store: cluster.incarnation_store.clone(),
            },
            auth: Some(AuthSection::Token {
                client_token_sha256: client_digest.to_string(),
                admin_token_sha256: admin_digest.to_string(),
                table_read_token_sha256: std::collections::BTreeMap::new(),
                // A rollback-mode node presents it to Rejoin on its peers.
                admin_token: rollback.then(|| admin_token.clone()),
            }),
        };
        let text = toml::to_string(&file).into_diagnostic()?;
        parse_node_config(&text).with_context(|| format!("node {id}'s config does not load"))?;
        let path = out.join(format!("node-{id}.toml"));
        fs::write(&path, text).into_diagnostic()?;
        written.push(path);
    }
    let tokens = toml::to_string(&Tokens { client_token, admin_token }).into_diagnostic()?;
    let path = out.join("tokens.toml");
    fs::write(&path, tokens).into_diagnostic()?;
    written.push(path);
    Ok(written)
}
