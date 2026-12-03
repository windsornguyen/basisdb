//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! What a supervisor asks a node: `/readyz` says whether it serves, and
//! `/metrics` reports each range's progress in Prometheus text format.

use std::fmt::Write as _;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use dedalus_raft::LogIndex;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{Histogram, exponential_buckets};
use prometheus_client::registry::Registry;

use crate::range::RangeId;
use crate::service::KvApi;

/// Proposal latency buckets, from half a millisecond to about 16 seconds.
const PROPOSAL_BUCKET_START: f64 = 0.0005;
const PROPOSAL_BUCKET_FACTOR: f64 = 2.0;
const PROPOSAL_BUCKETS: u16 = 16;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct RangeLabel {
    range: u64,
}

/// One range's Raft progress on this node, read under its machine lock.
pub(crate) struct Progress {
    /// The configured node id of the range's leader, if one is known.
    pub(crate) leader_slot: Option<u64>,
    pub(crate) is_leader: bool,
    pub(crate) commit: LogIndex,
    pub(crate) applied: LogIndex,
}

/// Every metric the node reports, one series per range.
pub(crate) struct Metrics {
    registry: Registry,
    applied: Family<RangeLabel, Gauge>,
    committed: Family<RangeLabel, Gauge>,
    leader: Family<RangeLabel, Gauge>,
    is_leader: Family<RangeLabel, Gauge>,
    proposals: Family<RangeLabel, Histogram, fn() -> Histogram>,
}

fn proposal_histogram() -> Histogram {
    Histogram::new(exponential_buckets(
        PROPOSAL_BUCKET_START,
        PROPOSAL_BUCKET_FACTOR,
        PROPOSAL_BUCKETS,
    ))
}

impl Metrics {
    pub(crate) fn new() -> Self {
        let mut registry = Registry::with_prefix("basisdb");
        let applied = Family::default();
        let committed = Family::default();
        let leader = Family::default();
        let is_leader = Family::default();
        let proposals = Family::new_with_constructor(proposal_histogram as fn() -> Histogram);
        registry.register("range_applied_index", "Last log index applied", applied.clone());
        registry.register(
            "range_commit_index",
            "Last log index known committed",
            committed.clone(),
        );
        registry.register(
            "range_leader_slot",
            "Node id of the leader, or 0 if none is known",
            leader.clone(),
        );
        registry.register(
            "range_is_leader",
            "1 while this node leads the range",
            is_leader.clone(),
        );
        registry.register(
            "range_proposal_duration_seconds",
            "Time from proposing a command to its result",
            proposals.clone(),
        );
        Self { registry, applied, committed, leader, is_leader, proposals }
    }

    /// The latency histogram of `range`'s proposals.
    pub(crate) fn proposals(&self, range: RangeId) -> Histogram {
        self.proposals.get_or_create(&RangeLabel { range: range.0 }).clone()
    }

    fn record(&self, range: RangeId, progress: &Progress) {
        let label = RangeLabel { range: range.0 };
        self.applied.get_or_create(&label).set(gauge(progress.applied));
        self.committed.get_or_create(&label).set(gauge(progress.commit));
        self.leader.get_or_create(&label).set(gauge(progress.leader_slot.unwrap_or(0)));
        self.is_leader.get_or_create(&label).set(i64::from(progress.is_leader));
    }
}

/// Gauges are signed, so an index past `i64::MAX` reads as the maximum.
fn gauge(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// `GET /metrics`: every range's progress, read at scrape time.
pub(crate) async fn metrics(State(api): State<Arc<KvApi>>) -> Result<String, StatusCode> {
    let metrics = api.ranges.metrics();
    for range in api.ranges.all() {
        metrics.record(range.id, &range.runtime.progress());
    }
    let mut text = String::new();
    encode(&mut text, &metrics.registry).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(text)
}

/// `GET /readyz`: ready once every range knows its leader and this node has
/// applied everything it knows committed. Otherwise 503, naming each range
/// that is not.
pub(crate) async fn readyz(State(api): State<Arc<KvApi>>) -> (StatusCode, String) {
    let mut waiting = String::new();
    if api.ranges.generation(api.ranges.first()) == 0 {
        let _ = writeln!(waiting, "range directory is not ready");
    }
    for range in api.ranges.all() {
        let progress = range.runtime.progress();
        if progress.leader_slot.is_none() {
            let _ = writeln!(waiting, "range {}: no leader is known", range.id);
        } else if progress.applied < progress.commit {
            let _ = writeln!(
                waiting,
                "range {}: applied {} of {} committed",
                range.id, progress.applied, progress.commit
            );
        }
    }
    if waiting.is_empty() {
        (StatusCode::OK, "ready\n".to_owned())
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, waiting)
    }
}
