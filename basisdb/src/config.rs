//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The node's TOML configuration file.

mod init;

pub(crate) use init::{NewCluster, write_cluster};

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use basisdb_core::{SharedString, fs};
use basisdb_node::{
    AdminToken, ClientAuth, Durability, IncarnationStore, NodeConfig, RaftKey, RetentionPolicy,
    Rollback, Slot, StoreConfig, TokenDigest, raft_config,
};
use basisdb_storage::StorageOptions;
use dedalus_raft::ReadOnly;
use miette::{Context, IntoDiagnostic, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
struct ConfigFile {
    node: NodeSection,
    storage: StorageSection,
    cluster: ClusterSection,
    #[serde(default)]
    consensus: ConsensusSection,
    #[serde(default)]
    durability: DurabilitySection,
    // Optional only so a missing section can name both modes; there is no default.
    auth: Option<AuthSection>,
    #[serde(default, skip_serializing_if = "TestingSection::is_default")]
    testing: TestingSection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tls: Option<TlsSection>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TlsSection {
    certificate: std::path::PathBuf,
    private_key: std::path::PathBuf,
    peer_ca: std::path::PathBuf,
    client_ca: std::path::PathBuf,
}

/// Limits that only a test moves from their defaults, to their extremes, so
/// rare paths run often on the one code path.
#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TestingSection {
    /// Applied entries the watch feed holds before a lagging watcher reads the store.
    #[serde(default = "default_watch_buffer")]
    watch_buffer: usize,
}

impl TestingSection {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for TestingSection {
    fn default() -> Self {
        Self { watch_buffer: default_watch_buffer() }
    }
}

fn default_watch_buffer() -> usize {
    StoreConfig::default().watch_buffer
}

/// Who may call the client API and the SQL listener.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
enum AuthSection {
    /// Bearer tokens, kept as SHA-256 digests.
    Token {
        client_token_sha256: String,
        admin_token_sha256: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        table_read_token_sha256: BTreeMap<String, String>,
        /// The plaintext admin token a rollback-mode node presents to `Rejoin`.
        admin_token: Option<String>,
    },
    /// Every caller is trusted, which only loopback addresses allow.
    #[serde(rename = "none")]
    Open {},
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct DurabilitySection {
    // Optional only so a missing key can name both choices; there is no default.
    disk: Option<Disk>,
    incarnation_store: Option<String>,
}

/// Whether the node's disk keeps every write it acknowledged.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Disk {
    /// Acknowledged writes survive every restart.
    Stable,
    /// The disk may restart from an earlier copy, as a Dedalus Machine does.
    Rollback,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct ConsensusSection {
    #[serde(default)]
    read: ReadMode,
}

/// How a leader confirms it still leads before serving a read.
#[derive(Debug, Default, Deserialize, Serialize)]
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

#[derive(Debug, Deserialize, Serialize)]
struct NodeSection {
    id: u64,
    /// The address peers and clients reach this node at.
    host: String,
    /// The address the listeners bind, such as 0.0.0.0; `host` when absent.
    listen: Option<IpAddr>,
    client_port: u16,
    raft_port: u16,
    /// Serve SQL over the Postgres wire protocol on this port.
    sql_port: Option<u16>,
}

#[derive(Debug, Deserialize, Serialize)]
struct StorageSection {
    data_dir: String,
    run_store_dir: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prefix_retention: Vec<PrefixRetention>,
    #[serde(default = "default_snapshot_entries")]
    snapshot_entries: u64,
    /// Log entries kept behind each snapshot for followers to catch up from.
    #[serde(default = "default_snapshot_catch_up_entries")]
    snapshot_catch_up_entries: u64,
    /// Key and value bytes of every stored version, past which puts are refused.
    #[serde(default = "default_max_store_bytes")]
    max_store_bytes: u64,
    /// Revisions of history kept before automatic compaction discards it.
    #[serde(default = "default_retain_versions")]
    retain_versions: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PrefixRetention {
    prefix: String,
    retention: String,
    period: String,
}

impl PrefixRetention {
    fn policy(self) -> Result<RetentionPolicy> {
        let millis = |duration: &str| -> Result<u64> {
            let split = duration.find(|c: char| !c.is_ascii_digit()).unwrap_or(duration.len());
            let (count, unit) = duration.split_at(split);
            let scale = match unit {
                "ms" => 1,
                "s" => 1000,
                "m" => 60 * 1000,
                "h" => 60 * 60 * 1000,
                "d" => 24 * 60 * 60 * 1000,
                "w" => 7 * 24 * 60 * 60 * 1000,
                _ => return Err(miette::miette!("duration unit must be ms, s, m, h, d, or w")),
            };
            let millis = count
                .parse::<u64>()
                .into_diagnostic()?
                .checked_mul(scale)
                .ok_or_else(|| miette::miette!("retention duration overflows milliseconds"))?;
            if millis == 0 {
                return Err(miette::miette!(
                    "retention durations must be at least one millisecond"
                ));
            }
            Ok(millis)
        };
        Ok(RetentionPolicy {
            prefix: self.prefix.into_bytes(),
            retain_ms: millis(&self.retention)?,
            period_ms: millis(&self.period)?,
        })
    }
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

/// Enough for a follower to ride out one snapshot install under steady writes.
pub(crate) const DEFAULT_SNAPSHOT_CATCH_UP_ENTRIES: u64 = 5000;

fn default_snapshot_catch_up_entries() -> u64 {
    DEFAULT_SNAPSHOT_CATCH_UP_ENTRIES
}

#[derive(Debug, Deserialize, Serialize)]
struct ClusterSection {
    /// Names the cluster's incarnation counters; required in rollback mode.
    name: Option<String>,
    raft_key: String,
    peers: Vec<PeerSection>,
    #[serde(default)]
    join: bool,
    /// Keys where one range ends and the next begins, in increasing order.
    #[serde(default)]
    split_keys: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct PeerSection {
    id: u64,
    host: String,
    raft_port: u16,
    /// Where the peer serves clients, which a follower names when it refuses.
    client_port: u16,
}

pub(crate) fn load_node_config(path: &Path) -> Result<NodeConfig> {
    let contents = fs::read_to_string(path)
        .into_diagnostic()
        .with_context(|| format!("reading configuration from `{}`", path.display()))?;
    parse_node_config_at(&contents, path.parent().unwrap_or(Path::new(".")))
        .with_context(|| format!("parsing `{}`", path.display()))
}

fn parse_node_config(contents: &str) -> Result<NodeConfig> {
    parse_node_config_at(contents, Path::new("."))
}

fn parse_node_config_at(contents: &str, base: &Path) -> Result<NodeConfig> {
    let config: ConfigFile = toml::from_str(contents).into_diagnostic()?;
    let tls = config
        .tls
        .as_ref()
        .map(|tls| {
            basisdb_node::TlsConfig::load(
                &base.join(&tls.certificate),
                &base.join(&tls.private_key),
                &base.join(&tls.peer_ca),
                &base.join(&tls.client_ca),
            )
            .map(std::sync::Arc::new)
            .map_err(|error| miette::miette!("{error:#}"))
        })
        .transpose()?;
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
    let client_peers = client_addrs(&config.cluster.peers)?;
    if client_peers.get(&slot) != Some(&client_addr) {
        return Err(miette::miette!(
            "cluster peer {slot} must list client_port {}, the node's own",
            config.node.client_port
        ));
    }
    let rollback = matches!(config.durability.disk, Some(Disk::Rollback));
    let listen = config.node.listen.unwrap_or(client_addr.ip());
    let bound = |addr: SocketAddr| SocketAddr::new(listen, addr.port());
    let binds = [Some(bound(client_addr)), sql_addr.map(bound)];
    let (auth, admin_token) = auth(config.auth.as_ref(), binds.iter().flatten(), rollback)?;
    let durability = durability(&config, admin_token)?;

    let retention: Vec<_> = config
        .storage
        .prefix_retention
        .into_iter()
        .map(PrefixRetention::policy)
        .collect::<Result<_>>()?;
    if !retention.is_empty() && config.storage.run_store_dir.is_none() {
        return Err(miette::miette!("prefix retention requires storage.run_store_dir"));
    }
    Ok(NodeConfig {
        tls,
        slot,
        listen,
        client_addr,
        raft_addr,
        peers,
        client_peers,
        raft_key,
        run_store_dir: config.storage.run_store_dir,
        retention,
        storage: StorageOptions {
            name: SharedString::from("default"),
            data_dir: SharedString::from(config.storage.data_dir),
        },
        consensus: raft_config(slot).with_read_only(config.consensus.read.into()),
        durability,
        join: config.cluster.join,
        split_keys: config.cluster.split_keys.into_iter().map(String::into_bytes).collect(),
        snapshot_entries: config.storage.snapshot_entries,
        snapshot_catch_up_entries: config.storage.snapshot_catch_up_entries,
        auth,
        sql_addr,
        snapshot_chunk_delay: Duration::ZERO,
        store: StoreConfig {
            max_bytes: config.storage.max_store_bytes,
            retain_versions: config.storage.retain_versions,
            watch_buffer: config.testing.watch_buffer,
        },
    })
}

fn durability(config: &ConfigFile, admin_token: Option<AdminToken>) -> Result<Durability> {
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
            let counter = IncarnationStore::s3(url, name).into_diagnostic()?;
            Ok(Durability::Rollback(Rollback { counter, admin_token }))
        }
    }
}

/// The client API's access rule, and the admin token a rollback-mode node presents to `Rejoin`.
fn auth<'a>(
    section: Option<&AuthSection>,
    mut binds: impl Iterator<Item = &'a SocketAddr>,
    rollback: bool,
) -> Result<(ClientAuth, Option<AdminToken>)> {
    match section {
        None => Err(miette::miette!("[auth] is required: mode = \"token\" or mode = \"none\"")),
        Some(AuthSection::Open {}) => match binds.find(|addr| !addr.ip().is_loopback()) {
            Some(addr) => Err(miette::miette!(
                "auth.mode = \"none\" trusts every caller, so it needs loopback addresses, \
                 and {addr} is not one"
            )),
            None => Ok((ClientAuth::Open, None)),
        },
        Some(AuthSection::Token {
            client_token_sha256,
            admin_token_sha256,
            admin_token,
            table_read_token_sha256,
        }) => {
            let client = TokenDigest::from_hex(client_token_sha256)
                .into_diagnostic()
                .context("auth.client_token_sha256")?;
            let admin = TokenDigest::from_hex(admin_token_sha256)
                .into_diagnostic()
                .context("auth.admin_token_sha256")?;
            let admin_token = rejoin_token(admin_token.as_deref(), admin, rollback)?;
            let mut used = BTreeSet::from([client, admin]);
            let mut readers = BTreeMap::new();
            for (table, hex) in table_read_token_sha256 {
                if !basisdb_sql::catalog::valid_name(table) {
                    return Err(miette::miette!(
                        "invalid table name {table:?} in auth.table_read_token_sha256"
                    ));
                }
                let digest = TokenDigest::from_hex(hex)
                    .into_diagnostic()
                    .with_context(|| format!("auth.table_read_token_sha256.{table}"))?;
                if !used.insert(digest) {
                    return Err(miette::miette!("table {table} requires a distinct reader token"));
                }
                readers.insert(table.clone(), digest);
            }
            Ok((ClientAuth::Token { client, admin, readers }, admin_token))
        }
    }
}

fn rejoin_token(
    token: Option<&str>,
    admin: TokenDigest,
    rollback: bool,
) -> Result<Option<AdminToken>> {
    match (token, rollback) {
        (None, false) => Ok(None),
        (None, true) => Err(miette::miette!(
            "auth.admin_token is required when durability.disk = \"rollback\", \
             because the node calls Rejoin on its peers"
        )),
        (Some(_), false) => Err(miette::miette!(
            "auth.admin_token is only for durability.disk = \"rollback\", whose nodes call Rejoin"
        )),
        (Some(token), true) => {
            let token = AdminToken::new(token).into_diagnostic()?;
            if token.digest() != admin {
                return Err(miette::miette!(
                    "auth.admin_token does not hash to auth.admin_token_sha256"
                ));
            }
            Ok(Some(token))
        }
    }
}

fn slot(id: u64) -> Result<Slot> {
    u32::try_from(id)
        .map(Slot)
        .map_err(|_| miette::miette!("node id {id} must be below 2^32, the incarnation's bits"))
}

fn client_addrs(peers: &[PeerSection]) -> Result<BTreeMap<Slot, SocketAddr>> {
    peers
        .iter()
        .map(|peer| Ok((slot(peer.id)?, resolve_peer_addr(&peer.host, peer.client_port)?)))
        .collect()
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
mod props;
#[cfg(test)]
mod tests {
    use super::*;

    /// Each reader credential grants one table and no client or admin operations.
    #[test]
    fn invariant_reader_credentials_are_distinct_and_name_valid_tables() {
        let client = TokenDigest::of(b"client");
        let admin = TokenDigest::of(b"admin");
        let reader = TokenDigest::of(b"reader");
        let base = include_str!("../../basisdb.example.toml").replace(
            "mode = \"none\"",
            &format!("mode = \"token\"\nclient_token_sha256 = \"{client}\"\nadmin_token_sha256 = \"{admin}\""),
        );
        for (grants, valid) in [
            (format!("orders = \"{reader}\""), true),
            (format!("orders = \"{admin}\""), false),
            (format!("orders = \"{client}\""), false),
            (format!("orders = \"{reader}\"\nusers = \"{reader}\""), false),
            (format!("\"bad/table\" = \"{reader}\""), false),
            ("orders = \"bad digest\"".into(), false),
        ] {
            let config = format!("{base}\n[auth.table_read_token_sha256]\n{grants}\n");
            assert_eq!(valid, parse_node_config(&config).is_ok(), "{grants}");
        }
    }

    #[test]
    fn reject_partial_tls_configuration() {
        let config = format!(
            "{}\n[tls]\ncertificate = \"missing.pem\"\n",
            include_str!("../../basisdb.example.toml")
        );
        assert!(parse_node_config(&config).is_err());
    }

    #[test]
    fn resolve_tls_files_from_the_configuration_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.toml");
        let contents = format!(
            "{}\n[tls]\ncertificate = \"certificate.pem\"\nprivate_key = \"key.pem\"\npeer_ca = \"peers.pem\"\nclient_ca = \"clients.pem\"\n",
            include_str!("../../basisdb.example.toml")
        );
        fs_err::write(&path, contents).unwrap();
        let error = load_node_config(&path).unwrap_err();
        let expected = dir.path().join("certificate.pem").display().to_string();
        assert!(error.chain().any(|cause| cause.to_string().contains(&expected)), "{error:?}");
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
    fn parse_prefix_retention_durations() {
        let example = include_str!("../../basisdb.example.toml");
        let enabled = example
            .replace("# run_store_dir", "run_store_dir")
            .replace("# [[storage.prefix_retention]]", "[[storage.prefix_retention]]")
            .replace("# prefix =", "prefix =")
            .replace("# retention =", "retention =")
            .replace("# period =", "period =");
        let config = parse_node_config(&enabled).unwrap();
        let [policy] = config.retention.as_slice() else { panic!("expected one policy") };
        assert_eq!(policy.prefix, b"logs/");
        assert_eq!(policy.retain_ms, 30 * 24 * 60 * 60 * 1000);
        assert_eq!(policy.period_ms, 60 * 60 * 1000);
        for (duration, expected) in [
            ("1ms", 1),
            ("2s", 2000),
            ("3m", 180_000),
            ("4h", 14_400_000),
            ("5d", 432_000_000),
            ("6w", 3_628_800_000),
        ] {
            let valid = enabled.replace("period = \"1h\"", &format!("period = \"{duration}\""));
            assert_eq!(parse_node_config(&valid).unwrap().retention[0].period_ms, expected);
        }
        for duration in ["", "1", "-1h", "1month", "1.5h", "18446744073709551615w"] {
            let invalid = enabled.replace("period = \"1h\"", &format!("period = \"{duration}\""));
            assert!(parse_node_config(&invalid).is_err(), "accepted {duration}");
        }
        let zero = enabled.replace("period = \"1h\"", "period = \"0ms\"");
        assert!(parse_node_config(&zero).is_err());
        let no_store = enabled.replace("run_store_dir =", "# run_store_dir =");
        assert!(parse_node_config(&no_store).is_err());
    }

    #[test]
    fn invariant_peer_ids_are_unique() {
        let contents = include_str!("../../basisdb.example.toml").replace(
            "peers = [\n  { id = 0, host = \"127.0.0.1\", client_port = 19090, raft_port = 19091 },\n]",
            "peers = [\n  { id = 0, host = \"127.0.0.1\", client_port = 19090, raft_port = 19091 },\n  { id = 0, host = \"127.0.0.1\", client_port = 19091, raft_port = 19092 },\n]",
        );

        let error = parse_node_config(&contents).unwrap_err();

        assert!(error.to_string().contains("duplicate node id 0"));
    }

    #[test]
    fn invariant_peer_addresses_are_unique() {
        let contents = include_str!("../../basisdb.example.toml").replace(
            "peers = [\n  { id = 0, host = \"127.0.0.1\", client_port = 19090, raft_port = 19091 },\n]",
            "peers = [\n  { id = 0, host = \"127.0.0.1\", client_port = 19090, raft_port = 19091 },\n  { id = 1, host = \"127.0.0.1\", client_port = 19090, raft_port = 19091 },\n]",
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
