//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Ranges: the keyspace cut at split keys, each span its own Raft group.
//!
//! A node hosts one runtime per range, each with its own Raft log, snapshot
//! and store under `ranges/<id>/` in the data directory. Every range shares
//! the node's identity, its WAL under `wal/` and its peer transport. A call is
//! served by the one range holding all of its keys.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

use basisdb_mvcc::KeyRange;
use basisdb_proto::generated::basisdb::kv::v1::CrossRange;
use basisdb_wal::WalOptions;
use connectrpc::{ConnectError, ErrorDetail};
use dedalus_raft::RaftNode;
use dedalus_raft::raft::Persistent;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::RwLock;
use tracing::info;

use crate::command::KvState;
use crate::config::{NodeConfig, RAFT_DIR, RANGES_DIR};
use crate::incarnation::{Boot, digest};
use crate::legacy;
use crate::metrics::Metrics;
use crate::node_wal::NodeWal;
use crate::runtime::{
    RaftRuntime, RangeBoot, RuntimeError, initial_state, retire, validate_config,
};
use crate::store::StoreError;
use crate::tables::SegmentCache;
use crate::transport::PeerTransport;

/// The Connect type name of the detail on every cross-range refusal.
const CROSS_RANGE_TYPE: &str = "basisdb.kv.v1.CrossRange";

/// A range's identity, numbered from 1 in key order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct RangeId(pub(crate) u64);

impl fmt::Display for RangeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The keys `[start, end)` one range holds; the last range has no end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) start: Vec<u8>,
    pub(crate) end: Option<Vec<u8>>,
}

impl Span {
    /// Whether every key of `range` is in this span.
    fn covers(&self, range: &KeyRange) -> bool {
        let starts_inside = match &range.0 {
            Bound::Included(start) | Bound::Excluded(start) => start >= &self.start,
            Bound::Unbounded => self.start.is_empty(),
        };
        let ends_inside = match (&range.1, &self.end) {
            (_, None) => true,
            (Bound::Unbounded, Some(_)) => false,
            (Bound::Included(last), Some(end)) => last < end,
            (Bound::Excluded(last), Some(end)) => last <= end,
        };
        starts_inside && ends_inside
    }
}

#[derive(Debug, Error)]
pub(crate) enum RangeError {
    #[error("cluster.split_keys must be non-empty and strictly increasing; {key:?} is not")]
    UnorderedSplit { key: String },
    #[error(
        "{} holds Raft state from before ranges; move raft/, snapshot/ and tables/ into {}",
        data_dir.display(),
        data_dir.join(RANGES_DIR).join("1").display()
    )]
    LegacyLayout { data_dir: std::path::PathBuf },
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
}

impl From<StoreError> for RangeError {
    fn from(error: StoreError) -> Self {
        Self::Runtime(error.into())
    }
}

/// One range's runtime and the state it applies to.
pub(crate) struct Range {
    pub(crate) id: RangeId,
    pub(crate) span: Span,
    pub(crate) runtime: Arc<RaftRuntime>,
    pub(crate) state: Arc<RwLock<KvState>>,
    pub(crate) tables: Arc<SegmentCache>,
}

/// Every range this node hosts, in key order, covering the whole keyspace.
pub(crate) struct Ranges {
    /// In key order, the first starting at the empty key.
    hosted: Vec<Range>,
    transport: Arc<PeerTransport>,
    metrics: Arc<Metrics>,
}

impl Ranges {
    /// Open one runtime per span of `config.split_keys`, every one as the
    /// member that one boot decision names from all their stored states.
    /// Nothing votes or acks before this returns.
    pub(crate) async fn open(config: &NodeConfig) -> Result<Self, RangeError> {
        let spans = spans(&config.split_keys)?;
        let data_dir = Path::new(config.storage.data_dir.as_str());
        if data_dir.join(RAFT_DIR).exists() {
            return Err(RangeError::LegacyLayout { data_dir: data_dir.to_path_buf() });
        }
        let ids: Vec<RangeId> = spans.iter().map(|(id, _)| *id).collect();
        let (boot, mut booted) = boot_ranges(config, &ids).await?;
        let transport = Arc::new(PeerTransport::new(
            config.raft_key.clone(),
            config.raft_addr,
            config.snapshot_chunk_delay,
        ));
        let metrics = Arc::new(Metrics::new());
        let mut ranges = Vec::with_capacity(spans.len());
        for (id, span) in spans {
            let state = Arc::new(RwLock::new(KvState::new()));
            let range_boot = booted.remove(&id).ok_or(StoreError::UnknownRange { range: id })?;
            let runtime = RaftRuntime::open(
                config.for_range(id),
                state.clone(),
                id,
                transport.clone(),
                metrics.proposals(id),
                range_boot,
            )
            .await?;
            let tables = Arc::new(SegmentCache::new(runtime.tables_dir()));
            ranges.push(Range { id, span, runtime: Arc::new(runtime), state, tables });
        }
        info!(member = %boot.member(), ?boot, ranges = ranges.len(), "decided Raft member");
        Ok(Self { hosted: ranges, transport, metrics })
    }

    /// Persist every range's Raft state and vouch for all of it at once in the
    /// incarnation counter, so the next boot resumes every range or none.
    pub(crate) async fn shutdown(&self, config: &NodeConfig) -> Result<(), RuntimeError> {
        let mut states = Vec::with_capacity(self.hosted.len());
        for range in &self.hosted {
            states.push(range.runtime.flush().await?);
        }
        let member = self.first().runtime.member();
        config.durability.release(member, &digest(&states)?).await?;
        info!(%member, ranges = states.len(), "recorded a clean shutdown");
        Ok(())
    }

    pub(crate) fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    pub(crate) fn transport(&self) -> &PeerTransport {
        &self.transport
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Range> {
        self.hosted.iter()
    }

    /// The range holding the empty key, which serves calls that name no key.
    pub(crate) fn first(&self) -> &Range {
        &self.hosted[0]
    }

    pub(crate) fn get(&self, id: RangeId) -> Option<&Range> {
        self.hosted.iter().find(|range| range.id == id)
    }

    /// The range a call names by id, where 0, protobuf's default, is the first.
    pub(crate) fn select(&self, id: u64) -> Result<&Range, ConnectError> {
        if id == 0 {
            return Ok(self.first());
        }
        self.get(RangeId(id))
            .ok_or_else(|| ConnectError::not_found(format!("this node hosts no range {id}")))
    }

    pub(crate) fn for_key(&self, key: &[u8]) -> &Range {
        let holder = self.hosted.iter().rposition(|range| range.span.start.as_slice() <= key);
        // The first range starts at the empty key, which every key follows.
        &self.hosted[holder.unwrap_or(0)]
    }

    /// The one range holding every key of `range`, or a typed refusal naming the ranges it spans.
    pub(crate) fn for_span(&self, range: &KeyRange) -> Result<&Range, ConnectError> {
        let start: &[u8] = match &range.0 {
            Bound::Included(key) | Bound::Excluded(key) => key,
            Bound::Unbounded => &[],
        };
        let holder = self.for_key(start);
        if holder.span.covers(range) {
            return Ok(holder);
        }
        let spanned = self.hosted.iter().filter(|candidate| overlaps(&candidate.span, range));
        Err(cross_range(spanned.map(|candidate| candidate.id)))
    }

    /// The one range holding every key in `keys`; the first range when there are none.
    pub(crate) fn for_keys<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a KeyRange>,
    ) -> Result<&Range, ConnectError> {
        let mut held: Option<&Range> = None;
        for keys in keys {
            let range = self.for_span(keys)?;
            match held {
                Some(holder) if holder.id != range.id => {
                    return Err(cross_range([holder.id, range.id].into_iter()));
                }
                _ => held = Some(range),
            }
        }
        Ok(held.unwrap_or_else(|| self.first()))
    }
}

/// Read every range's state from the node WAL, converting per-range WALs first, and decide one
/// boot for all of them; a rejoin retires that state and starts every range empty.
async fn boot_ranges(
    config: &NodeConfig,
    ids: &[RangeId],
) -> Result<(Boot, BTreeMap<RangeId, RangeBoot>), RangeError> {
    validate_config(config)?;
    let initial = initial_state(config);
    legacy::convert(config, ids, &initial).map_err(RuntimeError::from)?;
    let open = |initial: &Persistent| {
        let states = ids.iter().map(|id| (*id, initial.clone())).collect();
        NodeWal::open(&config.wal_dir(), WalOptions::default(), states).map_err(RuntimeError::from)
    };
    let (mut wal, mut states) = open(&initial)?;
    let ordered: Vec<Persistent> = states.values().cloned().collect();
    let boot = config.durability.boot(config.slot, &ordered).await.map_err(RuntimeError::from)?;
    let mut retired = None;
    if let Boot::Rejoin { member, stale } = boot {
        drop(wal);
        retired = Some(retire(config, ids, stale)?);
        let mut consensus = config.consensus.clone();
        consensus.id = member.node();
        (wal, states) = open(RaftNode::new(consensus, &[]).persistent())?;
    }
    let mut booted = BTreeMap::new();
    for (id, persistent) in states {
        let wal = wal.range(id).map_err(RuntimeError::from)?;
        let retired = retired.clone();
        booted.insert(id, RangeBoot { member: boot.member(), persistent, wal, retired });
    }
    Ok((boot, booted))
}

/// Cut the keyspace at `split_keys`, numbering the spans from 1.
pub(crate) fn spans(split_keys: &[Vec<u8>]) -> Result<Vec<(RangeId, Span)>, RangeError> {
    let mut spans = Vec::with_capacity(split_keys.len() + 1);
    let mut start = Vec::new();
    for key in split_keys {
        if key <= &start {
            return Err(RangeError::UnorderedSplit { key: String::from_utf8_lossy(key).into() });
        }
        let id = RangeId(spans.len() as u64 + 1);
        let span_start = std::mem::replace(&mut start, key.clone());
        spans.push((id, Span { start: span_start, end: Some(key.clone()) }));
    }
    spans.push((RangeId(spans.len() as u64 + 1), Span { start, end: None }));
    Ok(spans)
}

fn overlaps(span: &Span, range: &KeyRange) -> bool {
    let after_start = match (&range.1, span.start.as_slice()) {
        (Bound::Unbounded, _) => true,
        (Bound::Included(last), start) => last.as_slice() >= start,
        (Bound::Excluded(last), start) => last.as_slice() > start,
    };
    let before_end = match (&range.0, &span.end) {
        (_, None) | (Bound::Unbounded, _) => true,
        (Bound::Included(first) | Bound::Excluded(first), Some(end)) => first < end,
    };
    after_start && before_end
}

/// Refuse a call whose keys lie in more than one range, naming them as a typed detail.
fn cross_range(ranges: impl Iterator<Item = RangeId>) -> ConnectError {
    let range_ids: Vec<u64> = ranges.map(|range| range.0).collect();
    let names: Vec<String> = range_ids.iter().map(ToString::to_string).collect();
    let message = format!(
        "the keys of this call lie in ranges {}; a call may touch one range",
        names.join(", ")
    );
    let detail = CrossRange { range_ids, ..Default::default() };
    let mut error_detail = ErrorDetail::from_message(CROSS_RANGE_TYPE, &detail);
    error_detail.debug = serde_json::to_value(&detail).ok();
    ConnectError::invalid_argument(message).with_detail(error_detail)
}

#[cfg(test)]
impl Ranges {
    /// Open `config`'s ranges for a test that drives the first one directly.
    pub(crate) async fn open_first(
        config: &NodeConfig,
    ) -> Result<(Arc<Self>, Arc<RaftRuntime>, Arc<RwLock<KvState>>), RangeError> {
        let ranges = Arc::new(Self::open(config).await?);
        let first = ranges.first();
        let (runtime, state) = (first.runtime.clone(), first.state.clone());
        Ok((ranges, runtime, state))
    }
}
