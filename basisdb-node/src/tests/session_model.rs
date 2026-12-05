//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! State-machine property test for client session deduplication, ingest idempotency,
//! log-time session expiry, and snapshot preservation.

#![allow(clippy::needless_pass_by_value)]

use std::collections::BTreeMap;

use connectrpc::ErrorCode;
use dedalus_raft::{LogIndex, RaftNode, SnapshotMeta};
use futures_util::FutureExt;
use hegel::TestCase;
use hegel::generators as gs;

use crate::command::{KvApplyResult, KvCommand, KvEntry, KvState};
use crate::incarnation::{MemberId, Slot};
use crate::snapshot;
use crate::tables::Tables;

/// Matches `SESSION_TIMEOUT_MS` and `SESSION_SWEEP_INTERVAL_MS` in `command.rs`.
const SESSION_TIMEOUT_MS: u64 = 10 * 60 * 1000;
const SESSION_SWEEP_INTERVAL_MS: u64 = SESSION_TIMEOUT_MS / 10;

#[derive(Clone, PartialEq, Eq)]
enum RefReq {
    Ingest { table: String, lines: Vec<String> },
    Put { key: String, body: Vec<u8> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RefReply {
    Ingest { index: LogIndex, rows: usize },
    Put { etag: String, generation: u64 },
}

struct RefSession {
    sequence: u64,
    request: Option<RefReq>,
    reply: Option<RefReply>,
    last_active_ms: u64,
}

struct Model {
    state: KvState,
    index: LogIndex,
    clock_ms: u64,
    last_sweep_ms: u64,
    next_client_id: u64,
    sessions: BTreeMap<u64, RefSession>,
    tables: BTreeMap<String, Vec<String>>,
    kv: BTreeMap<String, (Vec<u8>, u64)>,
}

impl Model {
    fn new() -> Self {
        Self {
            state: KvState::new(),
            index: 0,
            clock_ms: 0,
            last_sweep_ms: 0,
            next_client_id: 1,
            sessions: BTreeMap::new(),
            tables: BTreeMap::new(),
            kv: BTreeMap::new(),
        }
    }

    fn advance(&mut self, at_ms: u64) -> LogIndex {
        self.index += 1;
        self.clock_ms = self.clock_ms.max(at_ms);
        if self.clock_ms.saturating_sub(self.last_sweep_ms) >= SESSION_SWEEP_INTERVAL_MS {
            let now = self.clock_ms;
            self.sessions.retain(|_, session| {
                now.saturating_sub(session.last_active_ms) <= SESSION_TIMEOUT_MS
            });
            self.last_sweep_ms = now;
        }
        self.index
    }

    fn draw_time(&self, tc: &TestCase) -> u64 {
        match tc.draw(gs::integers::<u8>().min_value(0).max_value(5)) {
            // Backwards clock from a lagging leader must never move log time backwards.
            0 => self
                .clock_ms
                .saturating_sub(tc.draw(gs::integers::<u64>().min_value(1).max_value(50_000))),
            // Jump past the sweep or expiry boundary occasionally.
            1 => self.clock_ms + SESSION_SWEEP_INTERVAL_MS,
            2 => self.clock_ms + SESSION_TIMEOUT_MS + 1,
            _ => self.clock_ms + tc.draw(gs::integers::<u64>().min_value(0).max_value(10_000)),
        }
    }

    fn draw_client(&self, tc: &TestCase) -> u64 {
        let pick = tc.draw(gs::integers::<u8>().min_value(0).max_value(5));
        if pick == 0 {
            return 0;
        }
        if pick == 1 || self.sessions.is_empty() {
            return self.next_client_id + u64::from(pick);
        }
        let ids: Vec<u64> = self.sessions.keys().copied().collect();
        ids[tc.draw(gs::integers::<usize>().min_value(0).max_value(ids.len() - 1))]
    }

    fn draw_sequence(&self, tc: &TestCase, client_id: u64) -> u64 {
        let current = self.sessions.get(&client_id).map_or(0, |s| s.sequence);
        match tc.draw(gs::integers::<u8>().min_value(0).max_value(5)) {
            0 => 0,
            1 => current,
            2 => current.saturating_sub(1),
            _ => current + tc.draw(gs::integers::<u64>().min_value(1).max_value(2)),
        }
    }

    fn draw_lines(tc: &TestCase) -> Vec<String> {
        let count = tc.draw(gs::integers::<usize>().min_value(1).max_value(4));
        (0..count)
            .map(|i| {
                let v = tc.draw(gs::integers::<u8>().min_value(0).max_value(3));
                format!("{{\"i\":{i},\"v\":{v}}}")
            })
            .collect()
    }

    fn check_tables(&self) {
        // Rebuilding from the reference rows also checks the bytes counted at apply.
        let expected = Tables::from(self.tables.clone());
        assert_eq!(self.state.tables, expected, "table rows diverged from reference");
    }
}

#[hegel::state_machine]
impl Model {
    #[rule(weight = 3.0)]
    fn register_session(&mut self, tc: TestCase) {
        let at_ms = self.draw_time(&tc);
        let index = self.advance(at_ms);
        let result = self
            .state
            .apply(index, KvEntry { at_ms, command: KvCommand::RegisterSession })
            .now_or_never()
            .expect("MVCC apply resolves immediately")
            .expect("register succeeds");
        let KvApplyResult::RegisterSession(resp) = result else {
            panic!("unexpected apply result");
        };
        assert_eq!(resp.client_id, self.next_client_id);
        self.sessions.insert(
            resp.client_id,
            RefSession { sequence: 0, request: None, reply: None, last_active_ms: self.clock_ms },
        );
        self.next_client_id += 1;
    }

    /// Exercise fresh, retried, stale, mismatched, expired, and missing-session ingests.
    #[rule(weight = 8.0)]
    fn ingest(&mut self, tc: TestCase) {
        let at_ms = self.draw_time(&tc);
        let client_id = self.draw_client(&tc);
        let sequence = self.draw_sequence(&tc, client_id);
        let table = ["docs", "events"][tc.draw(gs::integers::<usize>().min_value(0).max_value(1))]
            .to_owned();
        // Half the time when retrying the current sequence, reuse the exact cached lines.
        let lines = match self.sessions.get(&client_id) {
            Some(s) if s.sequence == sequence && tc.draw(gs::booleans()) => match &s.request {
                Some(RefReq::Ingest { lines, .. }) => lines.clone(),
                _ => Self::draw_lines(&tc),
            },
            _ => Self::draw_lines(&tc),
        };
        let table = match self.sessions.get(&client_id) {
            Some(s) if s.sequence == sequence && tc.draw(gs::booleans()) => match &s.request {
                Some(RefReq::Ingest { table, .. }) => table.clone(),
                _ => table,
            },
            _ => table,
        };

        let index = self.advance(at_ms);
        let cmd =
            KvCommand::Ingest { client_id, sequence, table: table.clone(), lines: lines.clone() };
        let actual = self
            .state
            .apply(index, KvEntry { at_ms, command: cmd })
            .now_or_never()
            .expect("MVCC apply resolves immediately");
        let req = RefReq::Ingest { table: table.clone(), lines: lines.clone() };

        if client_id == 0 || sequence == 0 {
            let err = actual.err().expect("zero client_id or sequence must fail");
            assert_eq!(err.code, ErrorCode::InvalidArgument);
            self.check_tables();
            return;
        }
        let Some(session) = self.sessions.get_mut(&client_id) else {
            let err = actual.err().expect("unknown or expired session must fail");
            assert_eq!(err.code, ErrorCode::InvalidArgument);
            self.check_tables();
            return;
        };
        if sequence < session.sequence {
            let err = actual.err().expect("stale sequence must fail");
            assert_eq!(err.code, ErrorCode::Aborted);
            self.check_tables();
            return;
        }
        if sequence == session.sequence {
            if session.request.as_ref() == Some(&req) {
                let KvApplyResult::Ingest { index: got_index, rows: got_rows } =
                    actual.expect("exact retry replays cached reply")
                else {
                    panic!("unexpected retry result");
                };
                assert_eq!(
                    Some(RefReply::Ingest { index: got_index, rows: got_rows }),
                    session.reply
                );
            } else {
                let err = actual.err().expect("mismatched reuse must fail");
                assert_eq!(err.code, ErrorCode::Aborted);
            }
            self.check_tables();
            return;
        }
        let KvApplyResult::Ingest { index: got_index, rows: got_rows } =
            actual.expect("fresh ingest applies")
        else {
            panic!("unexpected ingest result");
        };
        assert_eq!((got_index, got_rows), (index, lines.len()));
        self.tables.entry(table).or_default().extend(lines);
        session.sequence = sequence;
        session.request = Some(req);
        session.reply = Some(RefReply::Ingest { index, rows: got_rows });
        session.last_active_ms = self.clock_ms;
        self.check_tables();
    }

    #[rule(weight = 4.0)]
    fn put(&mut self, tc: TestCase) {
        let at_ms = self.draw_time(&tc);
        let client_id = self.draw_client(&tc);
        let sequence = self.draw_sequence(&tc, client_id);
        let key = format!("k{}", tc.draw(gs::integers::<u8>().min_value(0).max_value(3)));
        let body = vec![tc.draw(gs::integers::<u8>().min_value(0).max_value(3)); 4];
        let (key, body) = match self.sessions.get(&client_id) {
            Some(s) if s.sequence == sequence && tc.draw(gs::booleans()) => match &s.request {
                Some(RefReq::Put { key, body }) => (key.clone(), body.clone()),
                _ => (key, body),
            },
            _ => (key, body),
        };
        let index = self.advance(at_ms);
        let cmd = KvCommand::Put {
            client_id,
            sequence,
            namespace: "ns".to_owned(),
            key: key.clone(),
            body: body.clone(),
            if_match: String::new(),
            if_none_match: false,
        };
        let actual = self
            .state
            .apply(index, KvEntry { at_ms, command: cmd })
            .now_or_never()
            .expect("MVCC apply resolves immediately");
        let req = RefReq::Put { key: key.clone(), body: body.clone() };
        if client_id == 0 || sequence == 0 || !self.sessions.contains_key(&client_id) {
            assert_eq!(actual.err().expect("invalid session").code, ErrorCode::InvalidArgument);
            return;
        }
        let session = self.sessions.get_mut(&client_id).expect("checked above");
        if sequence < session.sequence {
            assert_eq!(actual.err().expect("stale sequence").code, ErrorCode::Aborted);
            return;
        }
        if sequence == session.sequence {
            if session.request.as_ref() == Some(&req) {
                let KvApplyResult::Put(resp) = actual.expect("exact put retry succeeds") else {
                    panic!("unexpected put retry result");
                };
                assert_eq!(
                    Some(RefReply::Put { etag: resp.etag, generation: resp.generation }),
                    session.reply
                );
            } else {
                assert_eq!(actual.err().expect("reused sequence").code, ErrorCode::Aborted);
            }
            return;
        }
        let KvApplyResult::Put(resp) = actual.expect("fresh put succeeds") else {
            panic!("unexpected put result");
        };
        assert_eq!(resp.generation, index);
        self.kv.insert(key, (body, index));
        session.sequence = sequence;
        session.request = Some(req);
        session.reply = Some(RefReply::Put { etag: resp.etag, generation: resp.generation });
        session.last_active_ms = self.clock_ms;
    }

    /// Snapshot and restore the state, proving sessions and tables survive identically.
    #[rule(weight = 1.5)]
    fn snapshot_round_trip(&mut self, _tc: TestCase) {
        let dir = tempfile::tempdir().expect("tempdir");
        let voter = MemberId::first(Slot(0)).node();
        let meta: SnapshotMeta =
            RaftNode::new(crate::raft_config(Slot(0)), &[voter]).snapshot_meta().clone();
        let image = snapshot::Image::new(meta, &self.state).expect("an image of the state");
        let temp = snapshot::write_temp(dir.path(), &image).expect("snapshot writes");
        snapshot::place(dir.path(), &temp).expect("snapshot lands");
        let (_, restored) = snapshot::read(dir.path()).expect("snapshot reads").expect("present");
        self.state = restored;
        self.check_tables();
    }
}

/// Invariant: table ingest and KV mutations apply at most once per `(client_id, sequence)`,
/// exact retries replay their cached reply without duplicating rows, stale or mismatched
/// sequence reuses fail with `Aborted`, sessions expire deterministically by monotonic log
/// time, and snapshots preserve all session and table state. Witness: Hegel drives
/// `KvState::apply` through random sessions, ingests, puts, clock moves, and snapshot
/// round-trips against an independent reference model.
#[hegel::test]
fn session_dedup_and_ingest_idempotency_match_model(tc: TestCase) {
    hegel::stateful::machine(Model::new()).steps(120).run(tc);
}
