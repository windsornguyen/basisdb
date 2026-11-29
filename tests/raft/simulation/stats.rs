//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
//! How deep each case's history reaches. A safety check finds only the bugs
//! its schedules reach, so these numbers say whether a run of the simulation
//! means anything. Set `HEGEL_STATISTICS=1` and run with `--nocapture` to see
//! their distribution over cases; otherwise recording them costs almost
//! nothing.

use std::collections::{BTreeMap, BTreeSet};

use basisdb_raft::Term;
use basisdb_raft::raft::RaftNode;
use hegel::TestCase;

use super::{Cluster, NODES};

pub(super) struct Stats {
    tc: TestCase,
    /// Rules that changed the cluster. Hegel does not count a rule that
    /// fails its assumptions as a step, and neither do these statistics.
    steps: u64,
    /// Steps after which no live node led.
    leaderless_steps: u64,
    /// Every (node, term) in which a node stood as candidate.
    candidacies: BTreeSet<(usize, Term)>,
    prevotes: u64,
    precandidate: [bool; NODES],
    ticks: u64,
    pub(super) delivered: u64,
    pub(super) dropped: u64,
    pub(super) cut: u64,
    pub(super) to_crashed: u64,
    pub(super) checks: u64,
    /// Settles that elected no leader committing in its own term.
    pub(super) unsettled: u64,
    /// What `observe_step` last saw: checks run and the sizes of the
    /// network, the cuts and the transfers. A rule that changes none of
    /// them was rejected.
    seen: (u64, usize, usize, usize),
}

impl Stats {
    pub(super) fn new(tc: TestCase) -> Self {
        Stats {
            tc,
            steps: 0,
            leaderless_steps: 0,
            candidacies: BTreeSet::new(),
            prevotes: 0,
            precandidate: [false; NODES],
            ticks: 0,
            delivered: 0,
            dropped: 0,
            cut: 0,
            to_crashed: 0,
            checks: 0,
            unsettled: 0,
            seen: (0, 0, 0, 0),
        }
    }

    pub(super) fn observe_role(&mut self, index: usize, node: &RaftNode) {
        if node.is_candidate() {
            self.candidacies.insert((index, node.term()));
        }
        let precandidate = node.is_precandidate();
        self.prevotes += u64::from(precandidate && !self.precandidate[index]);
        self.precandidate[index] = precandidate;
    }

    pub(super) fn elapsed(&mut self, ticks: u32) {
        self.ticks += u64::from(ticks);
    }
}

impl Cluster {
    pub(super) fn observe_step(&mut self) {
        let seen = (self.stats.checks, self.network.len(), self.cut.len(), self.snapshots.len());
        if seen == self.stats.seen {
            return;
        }
        self.stats.seen = seen;
        let leading = self.nodes.iter().flatten().any(RaftNode::is_leader);
        self.stats.steps += 1;
        self.stats.leaderless_steps += u64::from(!leading);
    }

    /// Record this case's totals as Hegel events, one observation per case.
    fn report(&self) {
        let stats = &self.stats;
        let mut per_term: BTreeMap<Term, u64> = BTreeMap::new();
        for committed in self.committed.values() {
            *per_term.entry(committed.entry.term).or_default() += 1;
        }
        let led = self.leaders.len() as f64;
        let commits_in_led_terms: u64 =
            self.leaders.keys().filter_map(|term| per_term.get(term)).sum();
        let values = [
            ("elections", stats.candidacies.len() as f64),
            ("prevotes", stats.prevotes as f64),
            ("terms_with_leader", led),
            ("max_committed_index", self.committed.keys().max().copied().unwrap_or(0) as f64),
            (
                "commits_per_led_term",
                if led > 0.0 { commits_in_led_terms as f64 / led } else { 0.0 },
            ),
            ("leaderless_fraction", stats.leaderless_steps as f64 / stats.steps.max(1) as f64),
            ("steps", stats.steps as f64),
            ("elapsed_ticks", stats.ticks as f64),
            ("messages_delivered", stats.delivered as f64),
            ("messages_dropped", stats.dropped as f64),
            ("messages_cut", stats.cut as f64),
            ("messages_to_crashed", stats.to_crashed as f64),
            ("unsettled_settles", stats.unsettled as f64),
        ];
        for (label, value) in values {
            stats.tc.event_value(label, value);
        }
    }
}

// The machine is dropped when its case ends, the one point that sees the
// whole history. A failing case unwinds instead, and reports nothing.
impl Drop for Cluster {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.report();
        }
    }
}
