//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Member identity for machines whose disks can roll back.
//!
//! A slot is the configured `[node] id`. On a disk that may roll back, each
//! boot takes an incarnation from a counter object that only conditional writes
//! change. Object storage does not roll back with the machine, so the counter
//! decides whether local Raft state is provably current: a clean shutdown
//! records a digest of that state, and the next boot resumes only if its state
//! still has that digest. Any other boot rejoins under a higher incarnation.

use std::fmt;
use std::sync::Arc;

use dedalus_raft::raft::Persistent;
use dedalus_raft::{Configuration, NodeId};
use object_store::aws::{AmazonS3Builder, S3ConditionalPut};
use object_store::path::Path as ObjectPath;
use object_store::{GetOptions, ObjectStore, PutMode, PutOptions, PutPayload, UpdateVersion};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tracing::info;

use crate::auth::encode_hex;
use crate::token::AdminToken;

const INCARNATION_BITS: u32 = 32;
const INCARNATION_MASK: u64 = (1 << INCARNATION_BITS) - 1;

/// The configured `[node] id`, which addresses key on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Slot(pub u32);

impl fmt::Display for Slot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// A Raft member id, `(slot << 32) | incarnation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MemberId(NodeId);

impl MemberId {
    /// The member a slot boots as at `incarnation`.
    #[must_use]
    pub fn new(slot: Slot, incarnation: u32) -> Self {
        Self(NodeId(u64::from(slot.0) << INCARNATION_BITS | u64::from(incarnation)))
    }

    /// The bootstrap member of a slot.
    #[must_use]
    pub fn first(slot: Slot) -> Self {
        Self::new(slot, 1)
    }

    /// The slot this member occupies.
    #[must_use]
    pub fn slot(self) -> Slot {
        Slot((self.0.0 >> INCARNATION_BITS) as u32)
    }

    /// The boot of the slot this member is.
    #[must_use]
    pub fn incarnation(self) -> u32 {
        (self.0.0 & INCARNATION_MASK) as u32
    }

    /// The id Raft knows this member by.
    #[must_use]
    pub fn node(self) -> NodeId {
        self.0
    }
}

impl From<NodeId> for MemberId {
    fn from(node: NodeId) -> Self {
        Self(node)
    }
}

impl fmt::Display for MemberId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} (slot {}, incarnation {})", self.0.0, self.slot(), self.incarnation())
    }
}

/// Whether the node's disk keeps every write it acknowledged.
#[derive(Debug, Clone)]
pub enum Durability {
    /// Acknowledged writes survive any restart, so every boot is incarnation 1.
    Stable,
    /// The disk may restart from an earlier copy, such as a Dedalus Machine epoch.
    Rollback(Rollback),
}

/// What a rollback-mode node needs to prove its state current or rejoin.
#[derive(Debug, Clone)]
pub struct Rollback {
    /// The counter objects.
    pub counter: IncarnationStore,
    /// Presented to `Rejoin` when the peers require tokens.
    pub admin_token: Option<AdminToken>,
}

/// How this boot joins the Raft group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Boot {
    /// The slot never booted in rollback mode, or the disk is stable: boot as today.
    Fresh(MemberId),
    /// A clean shutdown proved the local state current.
    Resume(MemberId),
    /// The local state is unproven; `stale` is the incarnation that wrote it.
    Rejoin { member: MemberId, stale: u32 },
}

impl Boot {
    pub(crate) fn member(self) -> MemberId {
        match self {
            Self::Fresh(member) | Self::Resume(member) | Self::Rejoin { member, .. } => member,
        }
    }
}

impl Durability {
    pub(crate) fn with_key(&self, key: Option<&basisdb_crypto::ClusterKey>) -> Self {
        let mut configured = self.clone();
        if let Self::Rollback(rollback) = &mut configured {
            rollback.counter = rollback.counter.clone().with_key(key);
        }
        configured
    }

    /// Decide one boot for every range of the node, from each range's stored
    /// Raft state. A stable disk is trusted, so the newest member any range's
    /// configuration names is this node, as after a recover.
    pub(crate) async fn boot(
        &self,
        slot: Slot,
        states: &[Persistent],
    ) -> Result<Boot, IncarnationError> {
        match self {
            Self::Stable => {
                let newest = states
                    .iter()
                    .filter_map(|persistent| newest_member(slot, &configuration(persistent)))
                    .max_by_key(|member| member.incarnation());
                Ok(Boot::Fresh(newest.unwrap_or(MemberId::first(slot))))
            }
            Self::Rollback(rollback) => rollback.counter.boot(slot, &digest(states)?).await,
        }
    }

    pub(crate) async fn release(
        &self,
        member: MemberId,
        digest: &str,
    ) -> Result<(), IncarnationError> {
        match self {
            Self::Stable => Ok(()),
            Self::Rollback(rollback) => rollback.counter.release(member, digest).await,
        }
    }
}

/// The counter object of one slot, `{"incarnation": n, "clean": digest?}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    incarnation: u32,
    clean: Option<String>,
}

/// The next incarnation of a slot, read but not yet taken.
#[derive(Debug)]
pub(crate) struct Reservation {
    pub(crate) member: MemberId,
    version: UpdateVersion,
}

/// Counter objects at `<prefix>/<cluster>/nodes/<slot>.json`.
#[derive(Debug, Clone)]
pub struct IncarnationStore {
    store: Arc<dyn ObjectStore>,
    prefix: ObjectPath,
    cluster: String,
    key: Option<basisdb_crypto::ClusterKey>,
}

/// Why the counter could not decide or record a boot.
#[derive(Debug, Error)]
pub enum IncarnationError {
    /// The configured store is not an S3 URL.
    #[error("incarnation_store {url} is not an s3://bucket/prefix URL")]
    NotS3 {
        /// The configured URL.
        url: String,
    },
    /// The configured store URL does not parse.
    #[error("incarnation_store is not a URL")]
    Url(#[from] url::ParseError),
    /// The store prefix is not a valid object path.
    #[error("incarnation_store prefix is not a valid object path")]
    Path(#[from] object_store::path::Error),
    /// Object storage failed.
    #[error("incarnation store request failed")]
    Store(#[from] object_store::Error),
    /// The counter object holds something else.
    #[error("counter object {path} is not an incarnation record")]
    Decode {
        /// The counter object.
        path: ObjectPath,
        /// Why it did not decode.
        #[source]
        source: serde_json::Error,
    },
    /// A record or digest could not be encoded.
    #[error("failed to encode an incarnation record")]
    Encode(#[source] serde_json::Error),
    /// The slot has booted 2^32 - 1 times.
    #[error("slot {slot} has used every incarnation")]
    Exhausted {
        /// The slot.
        slot: Slot,
    },
    /// A later boot of this slot took over, so this one cannot prove its state.
    #[error("counter object {path} names incarnation {found}, not this node's {member}")]
    Superseded {
        /// The counter object.
        path: ObjectPath,
        /// The incarnation the object holds.
        found: u32,
        /// This node.
        member: MemberId,
    },
    /// The counter object vanished.
    #[error("counter object {path} is missing")]
    Missing {
        /// The counter object.
        path: ObjectPath,
    },
}

impl IncarnationStore {
    /// Counter objects under `prefix` in `store`.
    #[must_use]
    pub fn new(store: Arc<dyn ObjectStore>, prefix: ObjectPath, cluster: String) -> Self {
        Self { store, prefix, cluster, key: None }
    }

    pub(crate) fn with_key(mut self, key: Option<&basisdb_crypto::ClusterKey>) -> Self {
        self.key = key.cloned();
        self
    }

    fn objects(&self) -> Arc<dyn ObjectStore> {
        if let Some(key) = &self.key {
            Arc::new(basisdb_storage::encryption::EncryptedStore::new(
                self.store.clone(),
                key.clone(),
            ))
        } else {
            self.store.clone()
        }
    }

    /// Counter objects at an `s3://bucket/prefix` URL, with credentials and endpoint from `AWS_*`.
    pub fn s3(url: &str, cluster: String) -> Result<Self, IncarnationError> {
        let parsed = url::Url::parse(url)?;
        if parsed.scheme() != "s3" {
            return Err(IncarnationError::NotS3 { url: url.to_owned() });
        }
        let prefix = ObjectPath::from_url_path(parsed.path())?;
        // The counter is sound only with If-Match and If-None-Match, so no environment may turn them off.
        let store = AmazonS3Builder::from_env()
            .with_url(url)
            .with_conditional_put(S3ConditionalPut::ETagMatch)
            .build()?;
        Ok(Self::new(Arc::new(store), prefix, cluster))
    }

    fn path(&self, slot: Slot) -> ObjectPath {
        self.prefix.clone().join(self.cluster.as_str()).join("nodes").join(format!("{slot}.json"))
    }

    /// Decide how this boot joins, consuming a clean-shutdown proof if one matches.
    async fn boot(&self, slot: Slot, digest: &str) -> Result<Boot, IncarnationError> {
        let path = self.path(slot);
        loop {
            let Some((record, version)) = self.read(&path).await? else {
                let first = Record { incarnation: 1, clean: None };
                if self.write(&path, &first, PutMode::Create).await? {
                    info!(%path, "created incarnation counter");
                    return Ok(Boot::Fresh(MemberId::first(slot)));
                }
                continue;
            };
            let mode = PutMode::Update(version);
            if record.clean.as_deref() == Some(digest) {
                let consumed = Record { incarnation: record.incarnation, clean: None };
                if self.write(&path, &consumed, mode).await? {
                    return Ok(Boot::Resume(MemberId::new(slot, record.incarnation)));
                }
                continue;
            }
            let incarnation =
                record.incarnation.checked_add(1).ok_or(IncarnationError::Exhausted { slot })?;
            let next = Record { incarnation, clean: None };
            if self.write(&path, &next, mode).await? {
                let member = MemberId::new(slot, incarnation);
                return Ok(Boot::Rejoin { member, stale: record.incarnation });
            }
        }
    }

    /// The member after the newest incarnation of `slot`, held until [`Self::vouch`] takes it.
    pub(crate) async fn reserve(&self, slot: Slot) -> Result<Reservation, IncarnationError> {
        let path = self.path(slot);
        let (record, version) = self
            .read(&path)
            .await?
            .ok_or_else(|| IncarnationError::Missing { path: path.clone() })?;
        let incarnation =
            record.incarnation.checked_add(1).ok_or(IncarnationError::Exhausted { slot })?;
        Ok(Reservation { member: MemberId::new(slot, incarnation), version })
    }

    /// Take the reserved incarnation with a proof of `digest`, so the next boot resumes as it.
    pub(crate) async fn vouch(
        &self,
        reservation: Reservation,
        digest: &str,
    ) -> Result<(), IncarnationError> {
        let Reservation { member, version } = reservation;
        let path = self.path(member.slot());
        let record = Record { incarnation: member.incarnation(), clean: Some(digest.to_owned()) };
        if self.write(&path, &record, PutMode::Update(version)).await? {
            return Ok(());
        }
        let found = self.read(&path).await?.map_or(0, |(record, _)| record.incarnation);
        Err(IncarnationError::Superseded { path, found, member })
    }

    /// Record that `member` stopped with Raft state of `digest`.
    async fn release(&self, member: MemberId, digest: &str) -> Result<(), IncarnationError> {
        let path = self.path(member.slot());
        let (record, version) = self
            .read(&path)
            .await?
            .ok_or_else(|| IncarnationError::Missing { path: path.clone() })?;
        if record.incarnation != member.incarnation() || record.clean.is_some() {
            return Err(IncarnationError::Superseded { path, found: record.incarnation, member });
        }
        let clean = Record { incarnation: member.incarnation(), clean: Some(digest.to_owned()) };
        if self.write(&path, &clean, PutMode::Update(version)).await? {
            return Ok(());
        }
        let found = self.read(&path).await?.map_or(0, |(record, _)| record.incarnation);
        Err(IncarnationError::Superseded { path, found, member })
    }

    async fn read(
        &self,
        path: &ObjectPath,
    ) -> Result<Option<(Record, UpdateVersion)>, IncarnationError> {
        let result = match self.objects().get_opts(path, GetOptions::default()).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let version = UpdateVersion {
            e_tag: result.meta.e_tag.clone(),
            version: result.meta.version.clone(),
        };
        let bytes = result.bytes().await?;
        let record = serde_json::from_slice(&bytes)
            .map_err(|source| IncarnationError::Decode { path: path.clone(), source })?;
        Ok(Some((record, version)))
    }

    /// Write `record` under `mode`; `false` means another boot changed the object first.
    async fn write(
        &self,
        path: &ObjectPath,
        record: &Record,
        mode: PutMode,
    ) -> Result<bool, IncarnationError> {
        let body = serde_json::to_vec(record).map_err(IncarnationError::Encode)?;
        let options = PutOptions { mode, ..PutOptions::default() };
        match self.objects().put_opts(path, PutPayload::from(body), options).await {
            Ok(_) => Ok(true),
            Err(
                object_store::Error::AlreadyExists { .. }
                | object_store::Error::Precondition { .. },
            ) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

/// The configuration in effect for `persistent`: its latest one (§4.1).
pub(crate) fn configuration(persistent: &Persistent) -> Configuration {
    let log = &persistent.log;
    log.config_at(log.last_index()).unwrap_or(&persistent.bootstrap_config).clone()
}

/// The highest incarnation of `slot` that `configuration` names.
pub(crate) fn newest_member(slot: Slot, configuration: &Configuration) -> Option<MemberId> {
    configuration
        .voters()
        .chain(configuration.learners())
        .map(MemberId::from)
        .filter(|member| member.slot() == slot)
        .max()
}

/// The SHA-256 of the Raft state a clean shutdown vouches for.
/// One digest over the Raft state of every range on a node, in range order,
/// so a clean shutdown proves all of them current or none.
pub(crate) fn digest(states: &[Persistent]) -> Result<String, IncarnationError> {
    let positions: Vec<_> = states
        .iter()
        .map(|persistent| {
            let log = &persistent.log;
            (
                persistent.term,
                persistent.voted_for,
                log.last_index(),
                log.last_term(),
                log.snapshot_index(),
            )
        })
        .collect();
    let encoded = serde_json::to_vec(&positions).map_err(IncarnationError::Encode)?;
    Ok(encode_hex(&Sha256::digest(encoded)))
}
