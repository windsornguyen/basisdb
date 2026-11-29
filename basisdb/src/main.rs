#![forbid(unsafe_code)]
//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

#[cfg(all(target_os = "linux", feature = "antithesis"))]
use antithesis_instrumentation as _;

use std::collections::BTreeMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use basisdb_core::{SharedString, fs, install_diagnostics};
use basisdb_node::{
    Durability, IncarnationStore, NodeConfig, RaftKey, Rollback, STALE_PREFIX, Slot, StoreConfig,
    raft_config,
};
use basisdb_raft::ReadOnly;
use basisdb_storage::StorageOptions;
use clap::{Parser, Subcommand};
use miette::{Context, IntoDiagnostic, Result};
use serde::Deserialize;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

#[derive(Debug, Parser)]
#[command(name = "bdb", author, version, about = "BasisDB database node", propagate_version = true)]
struct Cli {
    /// Increase logging verbosity (`-vv` enables trace-level logs).
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Disable ANSI colors in log output.
    #[arg(long, default_value_t = false)]
    no_color: bool,
    /// Disable rendering of progress indicators.
    #[arg(long, default_value_t = false)]
    no_progress: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Boot the BasisDB node using a configuration file.
    #[command(after_help = "Example:\n  bdb start --config examples/single-node.toml")]
    Start {
        /// Path to the config file.
        #[arg(long, default_value = "basisdb.toml")]
        config: PathBuf,
    },
    /// Validate the current configuration and exit.
    #[command(after_help = "Example:\n  bdb check-config --config examples/three-node/node-1.toml")]
    CheckConfig {
        /// Path to the config file.
        #[arg(long, default_value = "basisdb.toml")]
        config: PathBuf,
    },
    /// Rebuild a cluster that lost its quorum from this node's stale state.
    Recover {
        /// Start a one-node cluster from this node's most recent stale state.
        #[arg(long)]
        force_new_cluster: bool,
        /// Path to the config file.
        #[arg(long, default_value = "basisdb.toml")]
        config: PathBuf,
    },
    /// Write man pages or shell completions for release archives.
    #[command(hide = true, subcommand)]
    Generate(Generate),
}

#[derive(Debug, Subcommand)]
enum Generate {
    /// Write a man page for `bdb` and each of its commands.
    Man {
        /// Directory to write the pages into.
        dir: PathBuf,
    },
    /// Write the completion script for one shell.
    Completions {
        /// Shell to write the script for.
        shell: clap_complete::Shell,
        /// Directory to write the script into.
        dir: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    install_diagnostics()?;

    let cli = Cli::parse();
    init_tracing(cli.verbose, !cli.no_color)?;
    if cli.no_progress {
        tracing::debug!("progress disabled for this run");
    }

    match cli.command {
        Command::Start { config } => {
            let node_config = load_node_config(&config)?;
            tracing::info!(path = %config.display(), "booting node");
            basisdb_node::launch(node_config)
                .await
                .map_err(|error| miette::miette!("{error:#}"))?;
        }
        Command::CheckConfig { config } => {
            load_node_config(&config).context("configuration check failed")?;
            tracing::info!(path = %config.display(), "configuration OK");
        }
        Command::Recover { config, .. } => {
            let data_dir = load_node_config(&config)?.storage.data_dir;
            let data_dir = data_dir.as_str();
            return Err(miette::miette!(
                "bdb recover --force-new-cluster is not implemented in this alpha; \
                 the state rejoining boots could not prove current is kept in \
                 {data_dir}/{STALE_PREFIX}<incarnation>"
            ));
        }
        Command::Generate(generate) => write_generated(&generate)?,
    }

    Ok(())
}

fn write_generated(generate: &Generate) -> Result<()> {
    use clap::CommandFactory;

    let dir = match generate {
        Generate::Man { dir } | Generate::Completions { dir, .. } => dir,
    };
    fs::create_dir_all(dir)
        .into_diagnostic()
        .with_context(|| format!("creating `{}`", dir.display()))?;
    let mut command = Cli::command();
    match generate {
        Generate::Man { .. } => clap_mangen::generate_to(command, dir),
        Generate::Completions { shell, .. } => {
            clap_complete::generate_to(*shell, &mut command, "bdb", dir).map(drop)
        }
    }
    .into_diagnostic()
    .with_context(|| format!("writing into `{}`", dir.display()))
}

fn init_tracing(verbosity: u8, color_enabled: bool) -> Result<()> {
    let default_filter = if verbosity == 0 {
        "info"
    } else if verbosity == 1 {
        "basisdb=debug"
    } else {
        "basisdb=trace"
    };
    let filter = if std::env::var_os("RUST_LOG").is_some() {
        let value = std::env::var("RUST_LOG").into_diagnostic()?;
        EnvFilter::try_new(value).into_diagnostic()?
    } else {
        EnvFilter::new(default_filter)
    };

    let fmt_layer = fmt::layer()
        .with_target(verbosity > 0)
        .with_ansi(color_enabled)
        .with_timer(fmt::time::UtcTime::rfc_3339());

    tracing_subscriber::registry().with(filter).with(fmt_layer).try_init().into_diagnostic()
}

#[derive(Debug, Deserialize)]
struct ConfigFile {
    node: NodeSection,
    storage: StorageSection,
    cluster: ClusterSection,
    #[serde(default)]
    consensus: ConsensusSection,
    #[serde(default)]
    durability: DurabilitySection,
}

#[derive(Debug, Default, Deserialize)]
struct DurabilitySection {
    // Optional only so a missing key can name both choices; there is no default.
    disk: Option<Disk>,
    incarnation_store: Option<String>,
}

/// Whether the node's disk keeps every write it acknowledged.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Disk {
    /// Acknowledged writes survive every restart.
    Stable,
    /// The disk may restart from an earlier copy, as a Dedalus Machine does.
    Rollback,
}

#[derive(Debug, Default, Deserialize)]
struct ConsensusSection {
    #[serde(default)]
    read: ReadMode,
}

/// How a leader confirms it still leads before serving a read.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ReadMode {
    /// A quorum confirms each read (§6.4).
    #[default]
    Index,
    /// A quorum's recent confirmation serves reads for a lease, safe only under bounded clock drift (§6.4.1).
    Lease,
}

impl From<ReadMode> for ReadOnly {
    fn from(mode: ReadMode) -> Self {
        match mode {
            ReadMode::Index => Self::Safe,
            ReadMode::Lease => Self::LeaseBased,
        }
    }
}

#[derive(Debug, Deserialize)]
struct NodeSection {
    id: u64,
    host: String,
    client_port: u16,
    raft_port: u16,
    /// Serve SQL over the Postgres wire protocol on this port.
    sql_port: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct StorageSection {
    data_dir: String,
    #[serde(default = "default_snapshot_entries")]
    snapshot_entries: u64,
    /// Key and value bytes of every stored version, past which puts are refused.
    #[serde(default = "default_max_store_bytes")]
    max_store_bytes: u64,
    /// Revisions of history kept before automatic compaction discards it.
    #[serde(default = "default_retain_versions")]
    retain_versions: u64,
}

fn default_max_store_bytes() -> u64 {
    StoreConfig::default().max_bytes
}

fn default_retain_versions() -> u64 {
    StoreConfig::default().retain_versions
}

const DEFAULT_SNAPSHOT_ENTRIES: u64 = 8192;

fn default_snapshot_entries() -> u64 {
    DEFAULT_SNAPSHOT_ENTRIES
}

#[derive(Debug, Deserialize)]
struct ClusterSection {
    /// Names the cluster's incarnation counters; required in rollback mode.
    name: Option<String>,
    raft_key: String,
    peers: Vec<PeerSection>,
    #[serde(default)]
    join: bool,
}

#[derive(Debug, Deserialize)]
struct PeerSection {
    id: u64,
    host: String,
    raft_port: u16,
    /// Where the peer serves `Rejoin`; required in rollback mode.
    client_port: Option<u16>,
}

fn load_node_config(path: &Path) -> Result<NodeConfig> {
    let contents = fs::read_to_string(path)
        .into_diagnostic()
        .with_context(|| format!("reading configuration from `{}`", path.display()))?;
    parse_node_config(&contents).with_context(|| format!("parsing `{}`", path.display()))
}

fn parse_node_config(contents: &str) -> Result<NodeConfig> {
    let config: ConfigFile = toml::from_str(contents).into_diagnostic()?;
    let slot = slot(config.node.id)?;
    let client_addr = resolve_peer_addr(&config.node.host, config.node.client_port)?;
    let raft_addr = resolve_peer_addr(&config.node.host, config.node.raft_port)?;
    let sql_addr =
        config.node.sql_port.map(|port| resolve_peer_addr(&config.node.host, port)).transpose()?;
    let raft_key = RaftKey::from_hex(&config.cluster.raft_key).into_diagnostic()?;
    let peers = peer_addrs(&config.cluster.peers)?;
    match peers.get(&slot) {
        Some(peer_addr) if *peer_addr == raft_addr => {}
        Some(peer_addr) => {
            return Err(miette::miette!(
                "cluster peer {slot} is {peer_addr}, expected node Raft address {raft_addr}"
            ));
        }
        None => {
            return Err(miette::miette!("cluster.peers must include node.id {slot}"));
        }
    }
    let durability = durability(&config)?;

    Ok(NodeConfig {
        slot,
        client_addr,
        raft_addr,
        peers,
        raft_key,
        storage: StorageOptions {
            name: SharedString::from("default"),
            data_dir: SharedString::from(config.storage.data_dir),
        },
        consensus: raft_config(slot).with_read_only(config.consensus.read.into()),
        durability,
        join: config.cluster.join,
        snapshot_entries: config.storage.snapshot_entries,
        sql_addr,
        snapshot_chunk_delay: Duration::ZERO,
        store: StoreConfig {
            max_bytes: config.storage.max_store_bytes,
            retain_versions: config.storage.retain_versions,
        },
    })
}

fn durability(config: &ConfigFile) -> Result<Durability> {
    let section = &config.durability;
    match section.disk {
        None => Err(miette::miette!("durability.disk is required: \"stable\" or \"rollback\"")),
        Some(Disk::Stable) => Ok(Durability::Stable),
        Some(Disk::Rollback) => {
            let url = section.incarnation_store.as_deref().ok_or_else(|| {
                miette::miette!("durability.incarnation_store is required when disk = \"rollback\"")
            })?;
            let name = config.cluster.name.clone().ok_or_else(|| {
                miette::miette!("cluster.name is required when durability.disk = \"rollback\"")
            })?;
            let mut client_peers = BTreeMap::new();
            for peer in &config.cluster.peers {
                let port = peer.client_port.ok_or_else(|| {
                    miette::miette!(
                        "cluster peer {} needs client_port when durability.disk = \"rollback\"",
                        peer.id
                    )
                })?;
                client_peers.insert(slot(peer.id)?, resolve_peer_addr(&peer.host, port)?);
            }
            let counter = IncarnationStore::s3(url, name).into_diagnostic()?;
            Ok(Durability::Rollback(Rollback { counter, client_peers }))
        }
    }
}

fn slot(id: u64) -> Result<Slot> {
    u32::try_from(id)
        .map(Slot)
        .map_err(|_| miette::miette!("node id {id} must be below 2^32, the incarnation's bits"))
}

fn peer_addrs(peers: &[PeerSection]) -> Result<BTreeMap<Slot, SocketAddr>> {
    let mut addrs = BTreeMap::new();
    for peer in peers {
        let node_id = slot(peer.id)?;
        let addr = resolve_peer_addr(&peer.host, peer.raft_port)?;
        if addrs.values().any(|existing| *existing == addr) {
            return Err(miette::miette!("cluster.peers contains duplicate address {addr}"));
        }
        if addrs.insert(node_id, addr).is_some() {
            return Err(miette::miette!("cluster.peers contains duplicate node id {}", peer.id));
        }
    }
    if addrs.is_empty() {
        return Err(miette::miette!("cluster.peers must not be empty"));
    }
    Ok(addrs)
}

fn resolve_peer_addr(host: &str, port: u16) -> Result<SocketAddr> {
    let addrs = (host, port)
        .to_socket_addrs()
        .into_diagnostic()
        .with_context(|| format!("resolving peer address `{host}:{port}`"))?
        .collect::<Vec<_>>();
    match addrs.as_slice() {
        [addr] => Ok(*addr),
        [] => Err(miette::miette!("peer address `{host}:{port}` resolved to no addresses")),
        _ => Err(miette::miette!(
            "peer address `{host}:{port}` resolved ambiguously to {} addresses",
            addrs.len()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invariant_cli_identity_and_default_configuration_agree() {
        use clap::CommandFactory;

        assert_eq!(Cli::command().get_name(), "bdb");
        for command in ["start", "check-config"] {
            let cli = Cli::try_parse_from(["bdb", command]).unwrap();
            let (Command::Start { config }
            | Command::CheckConfig { config }
            | Command::Recover { config, .. }) = cli.command
            else {
                panic!("parsed `{command}` as another command");
            };
            assert_eq!(config, PathBuf::from("basisdb.toml"));
        }
    }

    #[test]
    fn invariant_startup_requires_a_configuration_file() {
        let dir = tempfile::tempdir().into_diagnostic().unwrap();
        let error = load_node_config(&dir.path().join("missing.toml")).unwrap_err();

        assert!(error.to_string().contains("missing"));
    }

    #[test]
    fn example_configuration_is_valid() {
        let config = parse_node_config(include_str!("../../basisdb.example.toml")).unwrap();

        assert_eq!(config.slot, Slot(0));
        assert_eq!(config.peers.len(), 1);
    }

    #[test]
    fn invariant_peer_ids_are_unique() {
        let contents = include_str!("../../basisdb.example.toml").replace(
            "peers = [\n  { id = 0, host = \"127.0.0.1\", raft_port = 19091 },\n]",
            "peers = [\n  { id = 0, host = \"127.0.0.1\", raft_port = 19091 },\n  { id = 0, host = \"127.0.0.1\", raft_port = 19092 },\n]",
        );

        let error = parse_node_config(&contents).unwrap_err();

        assert!(error.to_string().contains("duplicate node id 0"));
    }

    #[test]
    fn invariant_peer_addresses_are_unique() {
        let contents = include_str!("../../basisdb.example.toml").replace(
            "peers = [\n  { id = 0, host = \"127.0.0.1\", raft_port = 19091 },\n]",
            "peers = [\n  { id = 0, host = \"127.0.0.1\", raft_port = 19091 },\n  { id = 1, host = \"127.0.0.1\", raft_port = 19091 },\n]",
        );

        let error = parse_node_config(&contents).unwrap_err();

        assert!(error.to_string().contains("duplicate address 127.0.0.1:19091"));
    }

    #[test]
    fn invariant_raft_key_is_256_bits() {
        let contents = include_str!("../../basisdb.example.toml")
            .replace("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f", "short");

        let error = parse_node_config(&contents).unwrap_err();

        assert!(error.to_string().contains("64 hexadecimal characters"));
    }
}
