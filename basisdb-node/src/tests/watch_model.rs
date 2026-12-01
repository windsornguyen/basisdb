//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! State-machine property test for watches catching up across feed lag, snapshot
//! installs, and compaction.

#![allow(clippy::needless_pass_by_value)]

use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

use basisdb_mvcc::{KeyRange, Op, Store, Txn, Value};
use basisdb_proto::generated::basisdb::kv::v1::{WatchRequest, WatchResponse};
use connectrpc::{ConnectError, ErrorCode, ServiceStream};
use futures_util::{FutureExt, StreamExt};
use hegel::TestCase;
use hegel::generators as gs;
use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio::sync::RwLock;

use super::test_config;
use crate::command::{KvCommand, KvEntry, KvState};
use crate::config::StoreConfig;
use crate::range::Ranges;
use crate::service::KvApi;
use crate::txn::{Report, TxnCommand};

const KEYS: u8 = 6;

fn key(index: u8) -> Vec<u8> {
    vec![b'k', b'0' + index]
}

fn draw_u8(tc: &TestCase, max: u8) -> u8 {
    tc.draw(gs::integers::<u8>().min_value(0).max_value(max))
}

fn range_bytes(tc: &TestCase) -> (Vec<u8>, Vec<u8>, KeyRange) {
    match draw_u8(tc, 2) {
        0 => {
            let k = key(draw_u8(tc, KEYS - 1));
            (k.clone(), Vec::new(), (Bound::Included(k.clone()), Bound::Included(k)))
        }
        1 => {
            let a = draw_u8(tc, KEYS - 1);
            let b = tc.draw(gs::integers::<u8>().min_value(a + 1).max_value(KEYS));
            let start = key(a);
            let end = key(b);
            (start.clone(), end.clone(), (Bound::Included(start), Bound::Excluded(end)))
        }
        _ => (vec![0], vec![0], (Bound::Unbounded, Bound::Unbounded)),
    }
}

struct ActiveWatch {
    stream: ServiceStream<WatchResponse>,
    keys: KeyRange,
    /// Last revision already delivered to this watch.
    delivered: u64,
}

struct Model {
    rt: Runtime,
    _dir: TempDir,
    api: KvApi,
    state: Arc<RwLock<KvState>>,
    watch_buffer: usize,
    revision: u64,
    store_applied: u64,
    watermark: u64,
    /// Every applied write event in revision order, `(revision, key, value)`.
    history: Vec<(u64, Vec<u8>, Vec<u8>)>,
    watches: Vec<ActiveWatch>,
}

impl Model {
    fn new(tc: &TestCase) -> Self {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
        let dir = tempfile::tempdir().expect("tempdir");
        // Small broadcast buffers make watchers lag on every short burst.
        let watch_buffer = tc.draw(gs::integers::<usize>().min_value(1).max_value(4));
        let mut config = test_config(dir.path());
        config.store = StoreConfig { watch_buffer, ..StoreConfig::default() };
        let (ranges, _, state) =
            rt.block_on(Ranges::open_first(&config)).expect("open local range");
        let api = KvApi::new(ranges);
        Self {
            rt,
            _dir: dir,
            api,
            state,
            watch_buffer,
            revision: 0,
            store_applied: 0,
            watermark: 0,
            history: Vec::new(),
            watches: Vec::new(),
        }
    }

    fn apply_put(&mut self, k: Vec<u8>, val: Vec<u8>) {
        self.revision += 1;
        let rev = self.revision;
        let txn = Txn {
            compares: Vec::new(),
            success: vec![Op::Put { key: k.clone(), value: Value::Bytes(val.clone()) }],
            failure: Vec::new(),
        };
        let cmd = KvCommand::Txn {
            client_id: 0,
            sequence: 0,
            txn: TxnCommand { txn, success: vec![Report::default()], failure: Vec::new() },
        };
        let state = &self.state;
        self.rt
            .block_on(async {
                state
                    .write()
                    .await
                    .apply(rev, KvEntry { at_ms: 0, command: cmd })
                    .now_or_never()
                    .expect("MVCC apply resolves immediately")
            })
            .expect("put txn applies");
        self.store_applied = rev;
        self.history.push((rev, k, val));
    }

    fn next_expected(&self, watch: &ActiveWatch) -> Option<(u64, Vec<u8>, Vec<u8>)> {
        self.history
            .iter()
            .find(|(rev, k, _)| *rev > watch.delivered && watch.keys.contains(k))
            .cloned()
    }

    fn drain_one(&mut self, idx: usize) {
        let expected = self.next_expected(&self.watches[idx]);
        // Only poll when a matching event has been published, so a synced watch never blocks.
        if expected.is_none() {
            return;
        }
        let next: Option<Result<WatchResponse, ConnectError>> =
            self.rt.block_on(self.watches[idx].stream.next());
        let item = next.expect("watch ended silently without error");
        match item {
            Ok(resp) => {
                let (exp_rev, exp_key, exp_val) =
                    expected.expect("watch emitted an event when none matched");
                assert_eq!(resp.revision, exp_rev, "watch skipped or duplicated revision");
                assert_eq!(resp.events.len(), 1);
                let kv = &resp.events[0].kv;
                assert_eq!(kv.key, exp_key);
                assert_eq!(kv.value, exp_val);
                self.watches[idx].delivered = resp.revision;
            }
            Err(error) => {
                // Only compaction past the next needed revision may end a watch.
                assert_eq!(
                    error.code,
                    ErrorCode::OutOfRange,
                    "watch ended with unexpected error {error:?}"
                );
                assert!(
                    self.watches[idx].delivered < self.watermark,
                    "watch ended with OutOfRange while delivered {} >= watermark {}",
                    self.watches[idx].delivered,
                    self.watermark
                );
                let suffix = format!("the compaction watermark is {}", self.watermark);
                assert!(
                    error.message.as_deref().is_some_and(|m| m.ends_with(&suffix)),
                    "OutOfRange omitted watermark: {error:?}"
                );
                self.watches.swap_remove(idx);
            }
        }
    }
}

#[hegel::state_machine]
impl Model {
    #[rule(weight = 3.0)]
    fn open_watch(&mut self, tc: TestCase) {
        tc.assume(self.watches.len() < 4);
        let (start_key, range_end, keys) = range_bytes(&tc);
        let start_revision = match draw_u8(&tc, 3) {
            0 => 0,
            1 => 1,
            _ => tc.draw(gs::integers::<u64>().min_value(0).max_value(self.revision + 1)),
        };
        let req = WatchRequest { key: start_key, range_end, start_revision, ..Default::default() };
        let opened = self.rt.block_on(self.api.watch_from(req));
        let delivered = if start_revision == 0 { self.store_applied } else { start_revision - 1 };
        if start_revision > 0 && delivered < self.watermark {
            let err = opened.err().expect("compacted start must fail");
            assert_eq!(err.code, ErrorCode::OutOfRange);
            return;
        }
        let stream = opened.expect("valid watch opens");
        self.watches.push(ActiveWatch { stream, keys, delivered });
    }

    /// Commit a burst of 1..=8 writes, routinely overflowing `watch_buffer`.
    #[rule(weight = 6.0)]
    fn write_burst(&mut self, tc: TestCase) {
        let count = tc.draw(gs::integers::<usize>().min_value(1).max_value(8));
        for _ in 0..count {
            let k = key(draw_u8(&tc, KEYS - 1));
            let v = vec![draw_u8(&tc, 250)];
            self.apply_put(k, v);
        }
    }

    /// Replace `KvState` and its `Changes` channel, as installing a Raft snapshot does.
    #[rule(weight = 2.0)]
    fn install_snapshot(&mut self, _tc: TestCase) {
        let cap = self.watch_buffer;
        let state = &self.state;
        self.rt.block_on(async {
            let mut guard = state.write().await;
            let watermark = guard.store.watermark();
            let applied = guard.store.applied();
            let exported: Vec<_> =
                guard.store.pin(watermark).expect("pin watermark").export(applied).collect();
            let mut replacement = KvState::with_feed(cap);
            replacement.applied = guard.applied;
            replacement.store =
                Arc::new(Store::import(watermark, applied, exported).expect("import snapshot"));
            replacement.snapshots_installed = guard.snapshots_installed + 1;
            *guard = replacement;
        });
    }

    #[rule(weight = 1.5)]
    fn compact(&mut self, tc: TestCase) {
        tc.assume(self.store_applied > self.watermark);
        let below = tc.draw(
            gs::integers::<u64>().min_value(self.watermark + 1).max_value(self.store_applied),
        );
        let state = &self.state;
        self.rt.block_on(async {
            state
                .write()
                .await
                .apply(
                    self.revision + 1,
                    KvEntry { at_ms: 0, command: KvCommand::Compact { below } },
                )
                .now_or_never()
                .expect("MVCC apply resolves immediately")
                .expect("compact applies");
        });
        self.revision += 1;
        self.watermark = below;
    }

    #[rule(weight = 5.0)]
    fn read_watch(&mut self, tc: TestCase) {
        tc.assume(!self.watches.is_empty());
        let idx = tc.draw(gs::integers::<usize>().min_value(0).max_value(self.watches.len() - 1));
        self.drain_one(idx);
    }

    /// At checkpoints, drain every open watch through the current revision.
    #[rule(weight = 2.0)]
    fn catch_up_all(&mut self, _tc: TestCase) {
        let mut idx = 0;
        while idx < self.watches.len() {
            let before = self.watches.len();
            while idx < self.watches.len()
                && self.watches.len() == before
                && self.next_expected(&self.watches[idx]).is_some()
            {
                self.drain_one(idx);
            }
            if self.watches.len() == before {
                idx += 1;
            }
        }
    }
}

/// Invariant: a watch never terminates due to feed lag or snapshot installation, catches
/// up from MVCC history to deliver every matching event once in strict revision order,
/// and terminates with `OutOfRange` naming the watermark if and only if compaction passes
/// the next revision it needs. Witness: Hegel drives `KvApi::watch_from` with 1-to-4-entry
/// feed buffers through random bursts, snapshot swaps, compactions, and reads.
#[hegel::test]
fn lagging_watch_catches_up_without_dropping_or_repeating_events(tc: TestCase) {
    let model = Model::new(&tc);
    hegel::stateful::machine(model).steps(60).run(tc);
}
