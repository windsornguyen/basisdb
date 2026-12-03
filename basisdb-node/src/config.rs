//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Node runtime configuration.

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use basisdb_core::SharedString;
use basisdb_storage::StorageOptions;
use dedalus_raft::ConsensusConfig;
use thiserror::Error;

use crate::RaftKey;
use crate::incarnation::{Durability, MemberId, Slot};
use crate::range::RangeId;
use crate::token::ClientAuth;
use crate::transport::MAX_IN_FLIGHT_PER_PEER;
use crate::watch::CHANGES_BUFFER;

/// Command bytes per append, so the largest one stays under the transport's message limit.
const MAX_APPEND_COMMAND_BYTES: u64 = 128 * 1024;

/// Runtime configuration derived from CLI flags and config files.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    /// The configured `[node] id`; the Raft member id adds the incarnation.
    pub slot: Slot,
    /// The address every listener binds, such as `0.0.0.0`, which may differ
    /// from the advertised `client_addr` and `raft_addr`.
    pub listen: IpAddr,
    /// Address for the public database API.
    pub client_addr: SocketAddr,
    /// Address for authenticated Raft peer traffic.
    pub raft_addr: SocketAddr,
    /// Raft addresses of each slot known at startup; the replicated log adds more.
    pub peers: BTreeMap<Slot, SocketAddr>,
    /// Client API addresses of the same slots, where `Rejoin` is served and a
    /// follower sends clients to the leader.
    pub client_peers: BTreeMap<Slot, SocketAddr>,
    /// Shared key used to authenticate peer messages.
    pub raft_key: RaftKey,
    /// Mutual TLS identities and trust anchors for both HTTP listeners.
    pub tls: Option<Arc<crate::TlsConfig>>,
    /// Durable storage configuration.
    pub storage: StorageOptions,
    /// Cluster key required for every durable data file.
    pub encryption: Option<basisdb_crypto::ClusterKey>,
    /// Dedicated filesystem directory shared by all replicas of this cluster.
    pub run_store_dir: Option<PathBuf>,
    /// Expiration policies for time-ordered prefixes.
    pub retention: Vec<RetentionPolicy>,
    /// Raft state-machine configuration; the runtime sets `id` to the member it boots as.
    pub consensus: ConsensusConfig,
    /// Whether the disk keeps every acknowledged write.
    pub durability: Durability,
    /// Start with no voters, to be added to an existing cluster by its leader.
    pub join: bool,
    /// Keys where one range ends and the next begins; none serves one range.
    pub split_keys: Vec<Vec<u8>>,
    /// Applied entries past the last snapshot that trigger the next one.
    pub snapshot_entries: u64,
    /// Log entries kept behind each snapshot, so a follower that lags by fewer catches up from
    /// the log instead of installing a snapshot. A restart drops them until the next snapshot.
    pub snapshot_catch_up_entries: u64,
    /// Who may call the client API and the SQL listener.
    pub auth: ClientAuth,
    /// Address for SQL over the Postgres wire protocol, if served.
    pub sql_addr: Option<SocketAddr>,
    /// Pause before each snapshot chunk sent; zero outside tests, which use it to slow transfers.
    pub snapshot_chunk_delay: Duration,
    /// Limits on the versioned key store.
    pub store: StoreConfig,
}

/// Expire keys with an eight-byte, big-endian Unix millisecond timestamp
/// immediately after the prefix.
#[derive(Debug, Clone)]
pub struct RetentionPolicy {
    /// Raw bytes preceding the timestamp.
    pub prefix: Vec<u8>,
    /// The minimum age of an expired key in milliseconds.
    pub retain_ms: u64,
    /// How often the range leader proposes expiration, in milliseconds.
    pub period_ms: u64,
}

/// The `[storage]` settings of the versioned key store. Every node of a
/// cluster should share them: a leader admits writes by its own limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreConfig {
    /// Key and value bytes of every version held, past which the leader refuses new puts.
    pub max_bytes: u64,
    /// Revisions of history kept behind the applied index. Every tenth of
    /// it, the leader proposes compacting the history older than that.
    pub retain_versions: u64,
    /// Applied entries the watch feed holds before a lagging watcher reads the store.
    pub watch_buffer: usize,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self { max_bytes: 4 << 30, retain_versions: 100_000, watch_buffer: CHANGES_BUFFER }
    }
}

/// A node configuration that cannot name one node unambiguously.
#[derive(Debug, Error)]
pub(crate) enum ConfigError {
    #[error("cluster peers do not map slot {slot} to its Raft address {raft_addr}")]
    InvalidSelfPeer { slot: Slot, raft_addr: SocketAddr },
    #[error("cluster peers contain duplicate Raft address {address}")]
    DuplicatePeerAddress { address: SocketAddr },
    #[error("storage.snapshot_entries must be at least 1")]
    ZeroSnapshotEntries,
    #[error("prefix retention requires a sorted-run store")]
    RetentionRequiresRuns,
    #[error("retention policies require nonempty prefixes and positive durations")]
    InvalidRetention,
    #[error("retention policy prefixes must not overlap")]
    OverlappingRetention,
}

impl NodeConfig {
    /// Refuse a configuration whose peers miss this node's own address or name one twice.
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if self.snapshot_entries == 0 {
            return Err(ConfigError::ZeroSnapshotEntries);
        }
        if !self.retention.is_empty() && self.run_store_dir.is_none() {
            return Err(ConfigError::RetentionRequiresRuns);
        }
        let mut prefixes = Vec::new();
        for policy in &self.retention {
            if policy.prefix.is_empty()
                || policy.period_ms == 0
                || policy.retain_ms == 0
                || policy.prefix.len() + 8 > crate::versioned::MAX_STORE_KEY_BYTES
            {
                return Err(ConfigError::InvalidRetention);
            }
            prefixes.push(policy.prefix.as_slice());
        }
        prefixes.sort_unstable();
        if prefixes.windows(2).any(|pair| pair[1].starts_with(pair[0])) {
            return Err(ConfigError::OverlappingRetention);
        }
        if self.peers.get(&self.slot) != Some(&self.raft_addr) {
            return Err(ConfigError::InvalidSelfPeer {
                slot: self.slot,
                raft_addr: self.raft_addr,
            });
        }
        let mut addresses = HashSet::new();
        match self.peers.values().find(|address| !addresses.insert(**address)) {
            Some(address) => Err(ConfigError::DuplicatePeerAddress { address: *address }),
            None => Ok(()),
        }
    }

    /// Where a listener serving on the port of the advertised `addr` binds.
    #[must_use]
    pub(crate) fn bind(&self, addr: SocketAddr) -> SocketAddr {
        SocketAddr::new(self.listen, addr.port())
    }

    /// This configuration with its data directory narrowed to one range's.
    #[must_use]
    pub(crate) fn for_range(&self, range: RangeId) -> Self {
        let dir =
            Path::new(self.storage.data_dir.as_str()).join(RANGES_DIR).join(range.to_string());
        let mut config = self.clone();
        config.durability = config.durability.with_key(config.encryption.as_ref());
        config.storage.data_dir = SharedString::from(dir.to_string_lossy().into_owned());
        config
    }

    #[must_use]
    pub(crate) fn raft_dir(&self) -> PathBuf {
        Path::new(self.storage.data_dir.as_str()).join(RAFT_DIR)
    }

    #[must_use]
    pub(crate) fn snapshot_dir(&self) -> PathBuf {
        Path::new(self.storage.data_dir.as_str()).join(SNAPSHOT_DIR)
    }

    /// Where a rejoining boot keeps the state `incarnation` wrote.
    #[must_use]
    pub(crate) fn stale_dir(&self, incarnation: u32) -> PathBuf {
        Path::new(self.storage.data_dir.as_str()).join(format!("{STALE_PREFIX}{incarnation}"))
    }

    #[must_use]
    pub(crate) fn tables_dir(&self) -> PathBuf {
        Path::new(self.storage.data_dir.as_str()).join("tables")
    }
}

/// Where each range keeps its state, one directory per range id.
pub(crate) const RANGES_DIR: &str = "ranges";
/// The Raft WAL's directory, in a range's directory or a stale one.
pub(crate) const RAFT_DIR: &str = "raft";
/// The state-machine snapshot's directory, beside [`RAFT_DIR`].
pub(crate) const SNAPSHOT_DIR: &str = "snapshot";

/// Prefix of the directories that keep state a rejoining boot could not prove current.
pub const STALE_PREFIX: &str = "stale-";

#[must_use]
/// Build the Raft configuration required by the current node runtime.
pub fn raft_config(slot: Slot) -> ConsensusConfig {
    let mut config = ConsensusConfig::new(MemberId::first(slot).node());
    // JSON spends up to four bytes per command byte and a batch may overshoot by one entry.
    config.max_bytes_per_msg = MAX_APPEND_COMMAND_BYTES;
    config.max_inflight_msgs = MAX_IN_FLIGHT_PER_PEER;
    config
}
