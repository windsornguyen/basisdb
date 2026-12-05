//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Backward-validated optimistic concurrency completeness, the seven dialect
//! operation classes and the lowering functor laws from specifications 07 and 08.

use crate::txn::{
    any_entry_in_range, apply_map_mutation, apply_ops, apply_put_event, apply_single_op,
    check_atomic_targets, check_unique_branch_writes, eval_compares, eval_single_compare,
    eval_txn, event_changes_range, events_unchanged_since, events_wf, half_open_range,
    key_in_range, lemma_any_entry_in_range_iff, lemma_apply_ops_single,
    lemma_check_atomic_targets_non_atomic, lemma_eval_compares_all_true_iff,
    lemma_eval_compares_concat, lemma_metadata_compare_never_refuses, lemma_point_range_singleton,
    lemma_scan_lookup_some_implies_member, lemma_scan_range_ignores_future_events,
    lemma_scan_range_sound_and_complete, lemma_sorted_scan_entries_extensional,
    lemma_sorted_scan_entries_lookup_index, lemma_visible_at_ignores_future_events,
    lemma_visible_record_wf, op_point_write_key, point_range, read_key_at_snapshot,
    scan_entries_lookup, scan_range, scan_range_at, store_last_ts, store_wf, visible_at,
    visible_record, visible_value, Compare, CompareTarget, ComparesEval, KeyRange, LiveRecord,
    MapMutation, Op, OpResponse, RawKey, Store, StoreEvent, StoreEventKind, Timestamp, Txn,
    TxnExecResult,
};
use crate::value::{CompareOp, Value};
use vstd::prelude::*;

verus! {

// ============================================================================
// 1. Unchanged-Since Invariants and Absent-Delete Non-Interference
// ============================================================================

/// Dropping the last event of a well-formed event log preserves `events_wf`.
pub proof fn lemma_events_wf_drop_last(events: Seq<StoreEvent>)
    requires
        events_wf(events),
        events.len() > 0,
    ensures
        events_wf(events.drop_last()),
{
    let prev = events.drop_last();
    assert forall|i: int| 0 <= i < prev.len() implies (#[trigger] prev[i]).ts > 0 by {
        assert(prev[i] == events[i]);
    }
    assert forall|i: int, j: int|
        0 <= i < j < prev.len() implies (#[trigger] prev[i]).ts <= (#[trigger] prev[j]).ts by {
        assert(prev[i] == events[i]);
        assert(prev[j] == events[j]);
    }
    assert forall|i: int|
        0 <= i < prev.len() implies match (#[trigger] prev[i]).kind {
        StoreEventKind::Put { key: _, record } => {
            record.mod_ts == prev[i].ts && record.create_ts > 0
                && record.create_ts <= prev[i].ts && record.version_count >= 1
        }
        _ => true,
    } by {
        assert(prev[i] == events[i]);
    }
}

/// Once snapshot timestamps exceed the newest event in a well-formed log, `visible_at` stops changing.
pub proof fn lemma_visible_at_capped_at_last_ts(
    events: Seq<StoreEvent>,
    key: RawKey,
    t1: Timestamp,
    t2: Timestamp,
)
    requires
        events_wf(events),
        events.len() == 0 || events.last().ts <= t1,
        t1 <= t2,
    ensures
        visible_at(events, key, t1) == visible_at(events, key, t2),
    decreases events.len(),
{
    if events.len() > 0 {
        let prev = events.drop_last();
        lemma_events_wf_drop_last(events);
        if prev.len() > 0 {
            assert(events[prev.len() - 1] == prev.last());
            assert(events[events.len() - 1] == events.last());
            assert(prev.last().ts <= events.last().ts);
        }
        lemma_visible_at_capped_at_last_ts(prev, key, t1, t2);
    }
}

/// Specification 08 rule: deleting a key that had no live version is not a change under `UnchangedSince`.
pub proof fn lemma_delete_absent_key_not_a_change(
    events: Seq<StoreEvent>,
    key: RawKey,
    del_ts: Timestamp,
    range: KeyRange,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        visible_at(events, key, del_ts).is_none(),
        events_unchanged_since(events, range, snapshot, commit_ts),
    ensures
        events_unchanged_since(
            events.push(StoreEvent { ts: del_ts, kind: StoreEventKind::Tombstone { key } }),
            range,
            snapshot,
            commit_ts,
        ),
{
    let ev = StoreEvent { ts: del_ts, kind: StoreEventKind::Tombstone { key } };
    let next = events.push(ev);
    assert(next.drop_last() =~= events);
    assert(next.last() == ev);
    assert(!event_changes_range(events, ev, range));
}

/// If `events_unchanged_since` holds on `range` across `(snapshot, commit_ts]`, every key in `range` has identical visibility at `snapshot` and `commit_ts`.
pub proof fn lemma_unchanged_since_preserves_key_visibility(
    events: Seq<StoreEvent>,
    range: KeyRange,
    snapshot: Timestamp,
    commit_ts: Timestamp,
    key: RawKey,
)
    requires
        events_wf(events),
        snapshot <= commit_ts,
        events_unchanged_since(events, range, snapshot, commit_ts),
        key_in_range(key, range),
    ensures
        visible_at(events, key, commit_ts) == visible_at(events, key, snapshot),
    decreases events.len(),
{
    if events.len() > 0 {
        let prev = events.drop_last();
        let ev = events.last();
        lemma_events_wf_drop_last(events);
        lemma_unchanged_since_preserves_key_visibility(prev, range, snapshot, commit_ts, key);

        if ev.ts > commit_ts {
            assert(ev.ts > snapshot);
        } else if ev.ts <= snapshot {
            assert(ev.ts <= commit_ts);
        } else {
            assert(snapshot < ev.ts && ev.ts <= commit_ts);
            assert(!event_changes_range(prev, ev, range));
            if prev.len() > 0 {
                assert(events[prev.len() - 1] == prev.last());
                assert(events[events.len() - 1] == ev);
                assert(prev.last().ts <= ev.ts);
            }
            lemma_visible_at_capped_at_last_ts(prev, key, ev.ts, commit_ts);
            match ev.kind {
                StoreEventKind::Put { key: pk, .. } => {
                    assert(pk != key);
                }
                StoreEventKind::Tombstone { key: tk } => {
                    if tk == key {
                        assert(visible_at(prev, key, ev.ts).is_none());
                    }
                }
                StoreEventKind::RangeTombstone { range: del_range } => {
                    if key_in_range(key, del_range) {
                        if let Some(_rec) = visible_at(prev, key, ev.ts) {
                            lemma_scan_range_sound_and_complete(prev, del_range, ev.ts, key);
                            let scanned = scan_range_at(prev, del_range, ev.ts);
                            assert(scan_entries_lookup(scanned, key).is_some());
                            lemma_scan_lookup_some_implies_member(scanned, key);
                            let idx = choose|idx: int|
                                0 <= idx < scanned.len() && (#[trigger] scanned[idx]).0 == key;
                            lemma_any_entry_in_range_iff(scanned, range);
                            assert(any_entry_in_range(scanned, range));
                        }
                    }
                }
            }
        }
    }
}

/// If `events_unchanged_since` holds on `range` across `(snapshot, commit_ts]`, scanning `range` at `commit_ts` equals scanning `range` at `snapshot`.
pub proof fn lemma_unchanged_since_preserves_range_scan(
    events: Seq<StoreEvent>,
    range: KeyRange,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        events_wf(events),
        snapshot <= commit_ts,
        events_unchanged_since(events, range, snapshot, commit_ts),
    ensures
        scan_range_at(events, range, commit_ts) == scan_range_at(events, range, snapshot),
{
    let a = scan_range_at(events, range, commit_ts);
    let b = scan_range_at(events, range, snapshot);
    lemma_scan_range_sound_and_complete(events, range, commit_ts, Seq::empty());
    lemma_scan_range_sound_and_complete(events, range, snapshot, Seq::empty());
    assert forall|k: RawKey| #[trigger] scan_entries_lookup(a, k) == scan_entries_lookup(b, k) by {
        lemma_scan_range_sound_and_complete(events, range, commit_ts, k);
        lemma_scan_range_sound_and_complete(events, range, snapshot, k);
        if key_in_range(k, range) {
            lemma_unchanged_since_preserves_key_visibility(events, range, snapshot, commit_ts, k);
        }
    }
    lemma_sorted_scan_entries_extensional(a, b);
}

// ============================================================================
// 2. Optimistic Concurrency Completeness (Kung and Robinson 1981)
// ============================================================================

/// Read request issued by a store-dependent dialect operation.
pub enum ReadReq {
    Point(RawKey),
    Range(KeyRange),
}

/// Snapshot observation returned for a `ReadReq`.
pub enum ReadVal {
    Point(Option<LiveRecord>),
    Range(Seq<(RawKey, LiveRecord)>),
}

/// Evaluate a list of read requests against `store` at `ts`.
pub open spec fn eval_read_reqs(
    reqs: Seq<ReadReq>,
    store: Store,
    ts: Timestamp,
) -> Seq<ReadVal>
    decreases reqs.len(),
{
    if reqs.len() == 0 {
        Seq::empty()
    } else {
        let head = match reqs[0] {
            ReadReq::Point(k) => ReadVal::Point(visible_record(store, k, ts)),
            ReadReq::Range(r) => ReadVal::Range(scan_range(store, r, ts)),
        };
        seq![head] + eval_read_reqs(reqs.subrange(1, reqs.len() as int), store, ts)
    }
}

/// Build `UnchangedSince` compares covering every key and range in `reqs`.
pub open spec fn unchanged_compares_for_reads(
    reqs: Seq<ReadReq>,
    snapshot: Timestamp,
) -> Seq<Compare>
    decreases reqs.len(),
{
    if reqs.len() == 0 {
        Seq::empty()
    } else {
        let range = match reqs[0] {
            ReadReq::Point(k) => point_range(k),
            ReadReq::Range(r) => r,
        };
        let cmp = Compare::UnchangedSince { range, snapshot };
        seq![cmp] + unchanged_compares_for_reads(reqs.subrange(1, reqs.len() as int), snapshot)
    }
}

/// Arbitrary dialect operation whose writes and return value depend only on the store's read set.
pub struct StoreOp<Out> {
    pub reads: Seq<ReadReq>,
    pub compute: spec_fn(Seq<ReadVal>) -> (Seq<Op>, Out),
}

/// Reference semantics: run `op` atomically against `store` at `commit_ts`.
pub open spec fn run_op_atomically<Out>(
    op: StoreOp<Out>,
    store: Store,
    commit_ts: Timestamp,
) -> (TxnExecResult, Out) {
    let vals = eval_read_reqs(op.reads, store, commit_ts);
    let (writes, out) = (op.compute)(vals);
    let txn = Txn { compares: Seq::empty(), success: writes, failure: Seq::empty() };
    (eval_txn(txn, store, commit_ts), out)
}

/// Lower `op` by reading `store_s` at `snapshot` and validating `UnchangedSince` at commit.
pub open spec fn lower_optimistic_op<Out>(
    op: StoreOp<Out>,
    store_s: Store,
    snapshot: Timestamp,
) -> (Txn, Out) {
    let vals = eval_read_reqs(op.reads, store_s, snapshot);
    let (writes, out) = (op.compute)(vals);
    let txn = Txn {
        compares: unchanged_compares_for_reads(op.reads, snapshot),
        success: writes,
        failure: Seq::empty(),
    };
    (txn, out)
}

/// Helper proving that when all `unchanged_compares_for_reads` evaluate to `AllTrue`, reads at `commit_ts` on `store_tau` equal reads at `snapshot` on `store_s`.
proof fn lemma_unchanged_compares_imply_equal_reads(
    reqs: Seq<ReadReq>,
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        eval_compares(unchanged_compares_for_reads(reqs, snapshot), store_tau, commit_ts)
            == ComparesEval::AllTrue,
    ensures
        eval_read_reqs(reqs, store_tau, commit_ts) == eval_read_reqs(reqs, store_s, snapshot),
    decreases reqs.len(),
{
    if reqs.len() > 0 {
        let cmps = unchanged_compares_for_reads(reqs, snapshot);
        let rest_reqs = reqs.subrange(1, reqs.len() as int);
        let rest_cmps = unchanged_compares_for_reads(rest_reqs, snapshot);
        assert(cmps[0] == match reqs[0] {
            ReadReq::Point(k) => Compare::UnchangedSince { range: point_range(k), snapshot },
            ReadReq::Range(r) => Compare::UnchangedSince { range: r, snapshot },
        });
        assert(cmps.subrange(1, cmps.len() as int) =~= rest_cmps);
        assert(eval_single_compare(cmps[0], store_tau, commit_ts) == ComparesEval::AllTrue);
        assert(eval_compares(rest_cmps, store_tau, commit_ts) == ComparesEval::AllTrue);

        match reqs[0] {
            ReadReq::Point(k) => {
                lemma_point_range_singleton(k, k);
                lemma_unchanged_since_preserves_key_visibility(
                    store_tau.events,
                    point_range(k),
                    snapshot,
                    commit_ts,
                    k,
                );
                lemma_visible_at_ignores_future_events(store_s.events, later, k, snapshot);
            }
            ReadReq::Range(r) => {
                lemma_unchanged_since_preserves_range_scan(
                    store_tau.events,
                    r,
                    snapshot,
                    commit_ts,
                );
                lemma_scan_range_ignores_future_events(store_s.events, later, r, snapshot);
            }
        }
        lemma_unchanged_compares_imply_equal_reads(
            rest_reqs,
            store_s,
            later,
            store_tau,
            snapshot,
            commit_ts,
        );
    }
}

/// Helper showing `check_unique_branch_writes` on an empty branch is always `None`.
pub proof fn lemma_empty_branch_valid(store: Store, commit_ts: Timestamp)
    ensures
        check_unique_branch_writes(Seq::empty()).is_none(),
        check_atomic_targets(Seq::empty(), store, commit_ts).is_none(),
        apply_ops(Seq::empty(), store, commit_ts) == (store, Seq::<OpResponse>::empty()),
{
}

/// Completeness theorem (`spec/07` and `spec/08`): snapshot reads at `s` plus `UnchangedSince` compares make any committed store-dependent operation identical to atomic execution at `commit_ts`, and leave the store untouched on conflict or refusal.
pub proof fn lemma_optimistic_completeness<Out>(
    op: StoreOp<Out>,
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
    ensures
        ({
            let (txn, out_s) = lower_optimistic_op(op, store_s, snapshot);
            let res = eval_txn(txn, store_tau, commit_ts);
            match res {
                TxnExecResult::Committed { store: after, succeeded: true, responses } => {
                    (TxnExecResult::Committed { store: after, succeeded: true, responses }, out_s)
                        == run_op_atomically(op, store_tau, commit_ts)
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. } => {
                    after == store_tau
                }
                TxnExecResult::Refused { store: after, .. } => {
                    after == store_tau
                }
            }
        }),
{
    let (txn, out_s) = lower_optimistic_op(op, store_s, snapshot);
    lemma_empty_branch_valid(store_tau, commit_ts);
    match eval_txn(txn, store_tau, commit_ts) {
        TxnExecResult::Committed { store: after, succeeded: true, .. } => {
            lemma_unchanged_compares_imply_equal_reads(
                op.reads,
                store_s,
                later,
                store_tau,
                snapshot,
                commit_ts,
            );
            assert(eval_compares(Seq::empty(), store_tau, commit_ts) == ComparesEval::AllTrue);
        }
        TxnExecResult::Committed { store: after, succeeded: false, .. } => {
            assert(after == store_tau);
        }
        TxnExecResult::Refused { .. } => {}
    }
}

/// Next action of a multi-round interactive operation whose read requests adapt to earlier answers.
pub enum AdaptiveNext<Out> {
    ReadMore(ReadReq),
    Finish { writes: Seq<Op>, output: Out },
}

/// Execute an adaptive multi-round operation for up to `fuel` rounds against `store` at `ts`, collecting all read requests.
pub open spec fn run_adaptive_reads<Out>(
    step_fn: spec_fn(Seq<ReadVal>) -> AdaptiveNext<Out>,
    history: Seq<ReadVal>,
    store: Store,
    ts: Timestamp,
    fuel: nat,
) -> Option<(Seq<ReadReq>, Seq<Op>, Out)>
    decreases fuel,
{
    match step_fn(history) {
        AdaptiveNext::Finish { writes, output } => Some((Seq::empty(), writes, output)),
        AdaptiveNext::ReadMore(req) => {
            if fuel == 0 {
                None
            } else {
                let val = match req {
                    ReadReq::Point(k) => ReadVal::Point(visible_record(store, k, ts)),
                    ReadReq::Range(r) => ReadVal::Range(scan_range(store, r, ts)),
                };
                match run_adaptive_reads(step_fn, history.push(val), store, ts, (fuel - 1) as nat) {
                    Some((rest_reqs, writes, output)) => {
                        Some((seq![req] + rest_reqs, writes, output))
                    }
                    None => None,
                }
            }
        }
    }
}

/// Adaptive interactive completeness: even when each read request is chosen dynamically from prior answers, `UnchangedSince` over the collected trace makes commit at `commit_ts` identical to atomic execution at `commit_ts`.
pub proof fn lemma_adaptive_optimistic_completeness<Out>(
    step_fn: spec_fn(Seq<ReadVal>) -> AdaptiveNext<Out>,
    history: Seq<ReadVal>,
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
    fuel: nat,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        run_adaptive_reads(step_fn, history, store_s, snapshot, fuel).is_some(),
    ensures
        ({
            let (reqs, writes_s, out_s) =
                run_adaptive_reads(step_fn, history, store_s, snapshot, fuel).unwrap();
            let txn = Txn {
                compares: unchanged_compares_for_reads(reqs, snapshot),
                success: writes_s,
                failure: Seq::empty(),
            };
            match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, responses } => {
                    run_adaptive_reads(step_fn, history, store_tau, commit_ts, fuel)
                        == Some((reqs, writes_s, out_s))
                        && eval_txn(
                            Txn {
                                compares: Seq::empty(),
                                success: writes_s,
                                failure: Seq::empty(),
                            },
                            store_tau,
                            commit_ts,
                        ) == (TxnExecResult::Committed { store: after, succeeded: true, responses })
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. }
                | TxnExecResult::Refused { store: after, .. } => after == store_tau,
            }
        }),
{
    let (reqs, writes_s, out_s) =
        run_adaptive_reads(step_fn, history, store_s, snapshot, fuel).unwrap();
    let txn = Txn {
        compares: unchanged_compares_for_reads(reqs, snapshot),
        success: writes_s,
        failure: Seq::empty(),
    };
    lemma_empty_branch_valid(store_tau, commit_ts);
    if let TxnExecResult::Committed { succeeded: true, .. } = eval_txn(txn, store_tau, commit_ts) {
        lemma_adaptive_trace_replay(
            step_fn,
            history,
            store_s,
            later,
            store_tau,
            snapshot,
            commit_ts,
            fuel,
        );
        assert(eval_compares(Seq::empty(), store_tau, commit_ts) == ComparesEval::AllTrue);
    }
}

/// Inductive trace replay lemma for `lemma_adaptive_optimistic_completeness`.
proof fn lemma_adaptive_trace_replay<Out>(
    step_fn: spec_fn(Seq<ReadVal>) -> AdaptiveNext<Out>,
    history: Seq<ReadVal>,
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
    fuel: nat,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        run_adaptive_reads(step_fn, history, store_s, snapshot, fuel).is_some(),
        eval_compares(
            unchanged_compares_for_reads(
                run_adaptive_reads(step_fn, history, store_s, snapshot, fuel).unwrap().0,
                snapshot,
            ),
            store_tau,
            commit_ts,
        ) == ComparesEval::AllTrue,
    ensures
        run_adaptive_reads(step_fn, history, store_tau, commit_ts, fuel)
            == run_adaptive_reads(step_fn, history, store_s, snapshot, fuel),
    decreases fuel,
{
    match step_fn(history) {
        AdaptiveNext::Finish { .. } => {}
        AdaptiveNext::ReadMore(req) => {
            let (reqs, _, _) =
                run_adaptive_reads(step_fn, history, store_s, snapshot, fuel).unwrap();
            let val_s = match req {
                ReadReq::Point(k) => ReadVal::Point(visible_record(store_s, k, snapshot)),
                ReadReq::Range(r) => ReadVal::Range(scan_range(store_s, r, snapshot)),
            };
            let (rest_reqs, _, _) = run_adaptive_reads(
                step_fn,
                history.push(val_s),
                store_s,
                snapshot,
                (fuel - 1) as nat,
            )
            .unwrap();
            assert(reqs =~= seq![req] + rest_reqs);
            let cmps = unchanged_compares_for_reads(reqs, snapshot);
            let rest_cmps = unchanged_compares_for_reads(rest_reqs, snapshot);
            assert(reqs.subrange(1, reqs.len() as int) =~= rest_reqs);
            assert(cmps.subrange(1, cmps.len() as int) =~= rest_cmps);
            assert(eval_single_compare(cmps[0], store_tau, commit_ts) == ComparesEval::AllTrue);
            assert(eval_compares(rest_cmps, store_tau, commit_ts) == ComparesEval::AllTrue);

            match req {
                ReadReq::Point(k) => {
                    lemma_point_range_singleton(k, k);
                    lemma_unchanged_since_preserves_key_visibility(
                        store_tau.events,
                        point_range(k),
                        snapshot,
                        commit_ts,
                        k,
                    );
                    lemma_visible_at_ignores_future_events(store_s.events, later, k, snapshot);
                }
                ReadReq::Range(r) => {
                    lemma_unchanged_since_preserves_range_scan(
                        store_tau.events,
                        r,
                        snapshot,
                        commit_ts,
                    );
                    lemma_scan_range_ignores_future_events(store_s.events, later, r, snapshot);
                }
            }
            lemma_adaptive_trace_replay(
                step_fn,
                history.push(val_s),
                store_s,
                later,
                store_tau,
                snapshot,
                commit_ts,
                (fuel - 1) as nat,
            );
        }
    }
}

// ============================================================================
// 3. Narrower ModVersion Completeness
// ============================================================================

/// Pinning `ModVersion == expected_mod` (0 if absent, `rec.mod_ts` if live at `snapshot`) guarantees the exact same `Option<LiveRecord>` at `commit_ts`.
pub proof fn lemma_pinned_mod_version_preserves_record(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    key: RawKey,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        eval_single_compare(
            Compare::Point {
                key,
                target: CompareTarget::ModVersion {
                    op: CompareOp::Equal,
                    expected_ts: match visible_record(store_s, key, snapshot) {
                        Some(rec) => rec.mod_ts,
                        None => 0nat,
                    },
                },
            },
            store_tau,
            commit_ts,
        ) == ComparesEval::AllTrue,
    ensures
        visible_record(store_tau, key, commit_ts) == visible_record(store_s, key, snapshot),
{
    match visible_record(store_s, key, snapshot) {
        None => {
            if let Some(rec_tau) = visible_record(store_tau, key, commit_ts) {
                lemma_visible_record_wf(store_tau.events, key, commit_ts);
                assert(rec_tau.mod_ts > 0);
            }
        }
        Some(rec_s) => {
            lemma_visible_record_wf(store_s.events, key, snapshot);
            assert(rec_s.mod_ts > 0 && rec_s.mod_ts <= snapshot);
            lemma_no_later_touch_when_mod_ts_at_most_snapshot(
                store_s.events,
                later,
                key,
                snapshot,
                commit_ts,
            );
            lemma_visible_at_capped_at_last_ts(store_s.events, key, snapshot, commit_ts);
        }
    }
}

/// Helper showing that if `visible_at(prefix + later, key, commit_ts)` has `mod_ts <= snapshot` while all `later` events have `ts > snapshot`, no event in `later` changed `key` at or below `commit_ts`.
proof fn lemma_no_later_touch_when_mod_ts_at_most_snapshot(
    prefix: Seq<StoreEvent>,
    later: Seq<StoreEvent>,
    key: RawKey,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        events_wf(prefix + later),
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        match visible_at(prefix + later, key, commit_ts) {
            Some(rec) => rec.mod_ts <= snapshot,
            None => false,
        },
    ensures
        visible_at(prefix + later, key, commit_ts) == visible_at(prefix, key, commit_ts),
    decreases later.len(),
{
    if later.len() == 0 {
        assert(prefix + later =~= prefix);
    } else {
        let full = prefix + later;
        let later_init = later.drop_last();
        let ev = later.last();
        assert(full.last() == ev);
        assert(full.drop_last() =~= prefix + later_init);
        assert(later[later.len() - 1].ts > snapshot);
        lemma_events_wf_drop_last(full);
        assert forall|i: int| 0 <= i < later_init.len() implies (#[trigger] later_init[i]).ts > snapshot by {
            assert(later_init[i] == later[i]);
        }
        if ev.ts <= commit_ts {
            match ev.kind {
                StoreEventKind::Put { key: pk, record } => {
                    assert(full[full.len() - 1] == ev);
                    assert(record.mod_ts == ev.ts);
                    assert(pk != key);
                }
                StoreEventKind::Tombstone { key: tk } => {
                    assert(tk != key);
                }
                StoreEventKind::RangeTombstone { range } => {
                    assert(!key_in_range(key, range));
                }
            }
        }
        lemma_no_later_touch_when_mod_ts_at_most_snapshot(
            prefix,
            later_init,
            key,
            snapshot,
            commit_ts,
        );
    }
}

/// Build `ModVersion == current_or_0` point compares for each key in `keys` at `(store_s, snapshot)`.
pub open spec fn mod_version_guard_compares(
    store_s: Store,
    keys: Seq<RawKey>,
    snapshot: Timestamp,
) -> Seq<Compare> {
    Seq::new(
        keys.len(),
        |i: int| Compare::Point {
            key: keys[i],
            target: CompareTarget::ModVersion {
                op: CompareOp::Equal,
                expected_ts: match visible_record(store_s, keys[i], snapshot) {
                    Some(rec) => rec.mod_ts,
                    None => 0nat,
                },
            },
        },
    )
}

/// Every `ModVersion` compare in `mod_version_guard_compares` never refuses, and when held at `commit_ts` preserves each key's snapshot `LiveRecord`.
pub proof fn lemma_mod_version_guards_hold(
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    keys: Seq<RawKey>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_s),
        store_wf(store_tau),
        store_last_ts(store_s) <= snapshot,
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
    ensures
        ({
            let guards = mod_version_guard_compares(store_s, keys, snapshot);
            (forall|i: int|
                0 <= i < guards.len()
                    ==> !(eval_single_compare(#[trigger] guards[i], store_tau, commit_ts)
                        matches ComparesEval::Refused(_)))
                && (forall|i: int|
                    0 <= i < keys.len()
                        && eval_single_compare(guards[i], store_tau, commit_ts)
                            == ComparesEval::AllTrue
                        ==> visible_record(store_tau, #[trigger] keys[i], commit_ts)
                            == visible_record(store_s, keys[i], snapshot))
                && (eval_compares(guards, store_tau, commit_ts) == ComparesEval::AllTrue
                    ==> forall|i: int|
                        0 <= i < keys.len()
                            ==> visible_record(store_tau, #[trigger] keys[i], commit_ts)
                                == visible_record(store_s, keys[i], snapshot))
        }),
{
    let guards = mod_version_guard_compares(store_s, keys, snapshot);
    assert forall|i: int| 0 <= i < guards.len() implies !(eval_single_compare(
        #[trigger] guards[i],
        store_tau,
        commit_ts,
    ) matches ComparesEval::Refused(_)) by {
        lemma_metadata_compare_never_refuses(guards[i], store_tau, commit_ts);
    }
    assert forall|i: int|
        0 <= i < keys.len()
            && eval_single_compare(guards[i], store_tau, commit_ts) == ComparesEval::AllTrue
        implies visible_record(store_tau, #[trigger] keys[i], commit_ts)
            == visible_record(store_s, keys[i], snapshot) by {
        lemma_pinned_mod_version_preserves_record(
            store_s,
            later,
            store_tau,
            keys[i],
            snapshot,
            commit_ts,
        );
    }
    lemma_eval_compares_all_true_iff(guards, store_tau, commit_ts);
    if eval_compares(guards, store_tau, commit_ts) == ComparesEval::AllTrue {
        assert forall|i: int| 0 <= i < keys.len() implies visible_record(
            store_tau,
            #[trigger] keys[i],
            commit_ts,
        ) == visible_record(store_s, keys[i], snapshot) by {
            assert(eval_single_compare(guards[i], store_tau, commit_ts) == ComparesEval::AllTrue);
        }
    }
}

// ============================================================================
// 4. The Seven Operation Classes (Specification 07 Classification)
// ============================================================================

/// Schema 1 (Point read): read key `k` at snapshot `s`.
pub open spec fn schema_point_read(
    store: Store,
    key: RawKey,
    snapshot: Timestamp,
) -> Result<Option<LiveRecord>, Timestamp> {
    read_key_at_snapshot(store, key, snapshot)
}

/// Class 1 lemma: Point read returns the exact MVCC record of `key` at `snapshot` above the watermark and refuses with `Compacted` below it.
pub proof fn lemma_class_point_read(store: Store, key: RawKey, snapshot: Timestamp)
    ensures
        snapshot < store.watermark ==> schema_point_read(store, key, snapshot) == Err(store.watermark),
        snapshot >= store.watermark ==> schema_point_read(store, key, snapshot)
            == Ok(visible_record(store, key, snapshot)),
{
}

/// Schema 2 (Range read): scan `[start, end)` at snapshot `s`.
pub open spec fn schema_range_read(
    store: Store,
    start: RawKey,
    end: RawKey,
    snapshot: Timestamp,
) -> Result<Seq<(RawKey, LiveRecord)>, Timestamp> {
    if snapshot < store.watermark {
        Err(store.watermark)
    } else {
        Ok(scan_range(store, half_open_range(start, end), snapshot))
    }
}

/// Class 2 lemma: Range read returns all and only live records in `[start, end)` at `snapshot` in strict key order when above the watermark.
pub proof fn lemma_class_range_read(
    store: Store,
    start: RawKey,
    end: RawKey,
    snapshot: Timestamp,
    probe: RawKey,
)
    ensures
        snapshot < store.watermark ==> schema_range_read(store, start, end, snapshot)
            == Err(store.watermark),
        snapshot >= store.watermark ==> match schema_range_read(store, start, end, snapshot) {
            Ok(entries) => {
                entries == scan_range(store, half_open_range(start, end), snapshot)
                    && crate::txn::scan_entries_sorted(entries)
                    && (forall|i: int|
                        0 <= i < entries.len() ==> {
                            let rk = (#[trigger] entries[i]).0;
                            key_in_range(rk, half_open_range(start, end))
                                && visible_record(store, rk, snapshot) == Some(entries[i].1)
                        })
                    && scan_entries_lookup(entries, probe)
                        == if key_in_range(probe, half_open_range(start, end)) {
                            visible_record(store, probe, snapshot)
                        } else {
                            None
                        }
            }
            Err(_) => false,
        },
{
    if snapshot >= store.watermark {
        let range = half_open_range(start, end);
        let entries = scan_range(store, range, snapshot);
        lemma_scan_range_sound_and_complete(store.events, range, snapshot, probe);
        assert forall|i: int| 0 <= i < entries.len() implies {
            let rk = (#[trigger] entries[i]).0;
            key_in_range(rk, range) && visible_record(store, rk, snapshot) == Some(entries[i].1)
        } by {
            let rk = entries[i].0;
            lemma_sorted_scan_entries_lookup_index(entries, i);
            lemma_scan_range_sound_and_complete(store.events, range, snapshot, rk);
        }
    }
}

/// Schema 3 (Create): `C = [CreateVersion(key) == 0]`, `S = [Put(key, value)]`, `F = []`.
pub open spec fn schema_create(key: RawKey, value: Value) -> Txn {
    Txn {
        compares: seq![Compare::Point {
            key,
            target: CompareTarget::CreateVersion { op: CompareOp::Equal, expected_ts: 0 },
        }],
        success: seq![Op::Put { key, value }],
        failure: Seq::empty(),
    }
}

/// Helper proving a single-op branch without range deletes has unique branch writes.
pub proof fn lemma_single_op_branch_unique(op: Op)
    ensures
        check_unique_branch_writes(seq![op]).is_none(),
{
    let b = seq![op];
    assert forall|i: int, j: int|
        0 <= i < j < b.len() implies !(op_point_write_key(#[trigger] b[i]).is_some()
        && op_point_write_key(b[i]) == op_point_write_key(#[trigger] b[j])) by {}
    assert forall|i: int, j: int|
        0 <= i < b.len() && 0 <= j < b.len() && op_point_write_key(#[trigger] b[i]).is_some()
        implies !match #[trigger] b[j] {
            Op::DeleteRange { range } => key_in_range(op_point_write_key(b[i]).unwrap(), range),
            _ => false,
        } by {}
}

/// Class 3 lemma: Create never refuses, commits (`succeeded == true`) if and only if `key` was absent, and then holds `value` at `key` while preserving all other keys.
pub proof fn lemma_class_create(
    store: Store,
    key: RawKey,
    value: Value,
    commit_ts: Timestamp,
    other: RawKey,
)
    requires
        store_wf(store),
        commit_ts > store_last_ts(store),
    ensures
        match eval_txn(schema_create(key, value), store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, .. } => {
                (succeeded <==> visible_record(store, key, commit_ts).is_none())
                    && (succeeded ==> (
                        after == apply_put_event(store, key, value, commit_ts)
                        && visible_record(after, key, commit_ts) == Some(LiveRecord {
                            value,
                            create_ts: commit_ts,
                            mod_ts: commit_ts,
                            version_count: 1,
                        })
                        && (other != key ==> visible_record(after, other, commit_ts)
                            == visible_record(store, other, commit_ts))
                    ))
                    && (!succeeded ==> after == store)
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    let txn = schema_create(key, value);
    lemma_single_op_branch_unique(Op::Put { key, value });
    lemma_empty_branch_valid(store, commit_ts);
    lemma_metadata_compare_never_refuses(txn.compares[0], store, commit_ts);
    lemma_eval_compares_all_true_iff(txn.compares, store, commit_ts);
    lemma_check_atomic_targets_non_atomic(txn.success, store, commit_ts);
    lemma_apply_ops_single(Op::Put { key, value }, store, commit_ts);
    if let Some(rec) = visible_record(store, key, commit_ts) {
        lemma_visible_record_wf(store.events, key, commit_ts);
        assert(rec.create_ts > 0);
        assert(eval_single_compare(txn.compares[0], store, commit_ts) == ComparesEval::SomeFalse);
    } else {
        assert(eval_single_compare(txn.compares[0], store, commit_ts) == ComparesEval::AllTrue);
        let after = apply_put_event(store, key, value, commit_ts);
        assert(after.events.drop_last() =~= store.events);
    }
}

/// Schema 4 (Replace): `C = [ModVersion(key) == expected_mod_ts]`, `S = [Put(key, value)]`, `F = []`.
pub open spec fn schema_replace(key: RawKey, expected_mod_ts: Timestamp, value: Value) -> Txn {
    Txn {
        compares: seq![Compare::Point {
            key,
            target: CompareTarget::ModVersion {
                op: CompareOp::Equal,
                expected_ts: expected_mod_ts,
            },
        }],
        success: seq![Op::Put { key, value }],
        failure: Seq::empty(),
    }
}

/// Class 4 lemma: Replace never refuses, commits (`succeeded == true`) if and only if `key`'s mod version equals `expected_mod_ts`, and then stores `value` at `key` while preserving all other keys.
pub proof fn lemma_class_replace(
    store: Store,
    key: RawKey,
    expected_mod_ts: Timestamp,
    value: Value,
    commit_ts: Timestamp,
    other: RawKey,
)
    requires
        store_wf(store),
        commit_ts > store_last_ts(store),
    ensures
        match eval_txn(schema_replace(key, expected_mod_ts, value), store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, .. } => {
                let cur_mod = match visible_record(store, key, commit_ts) {
                    Some(rec) => rec.mod_ts,
                    None => 0nat,
                };
                (succeeded <==> cur_mod == expected_mod_ts)
                    && (succeeded ==> (
                        after == apply_put_event(store, key, value, commit_ts)
                        && visible_value(after, key, commit_ts) == Some(value)
                        && (other != key ==> visible_record(after, other, commit_ts)
                            == visible_record(store, other, commit_ts))
                    ))
                    && (!succeeded ==> after == store)
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    let txn = schema_replace(key, expected_mod_ts, value);
    lemma_single_op_branch_unique(Op::Put { key, value });
    lemma_empty_branch_valid(store, commit_ts);
    lemma_metadata_compare_never_refuses(txn.compares[0], store, commit_ts);
    lemma_eval_compares_all_true_iff(txn.compares, store, commit_ts);
    lemma_check_atomic_targets_non_atomic(txn.success, store, commit_ts);
    lemma_apply_ops_single(Op::Put { key, value }, store, commit_ts);
    let cur_mod = match visible_record(store, key, commit_ts) {
        Some(rec) => rec.mod_ts,
        None => 0nat,
    };
    if cur_mod == expected_mod_ts {
        assert(eval_single_compare(txn.compares[0], store, commit_ts) == ComparesEval::AllTrue);
        let after = apply_put_event(store, key, value, commit_ts);
        assert(after.events.drop_last() =~= store.events);
    } else {
        assert(eval_single_compare(txn.compares[0], store, commit_ts) == ComparesEval::SomeFalse);
    }
}

/// Schema 5 (Mutate): `C = field_compares`, `S = [MutateMap(key, map_mutation)]`, `F = []`.
pub open spec fn schema_mutate(
    key: RawKey,
    field_compares: Seq<Compare>,
    map_mutation: MapMutation,
) -> Txn {
    Txn {
        compares: field_compares,
        success: seq![Op::MutateMap { key, map_mutation }],
        failure: Seq::empty(),
    }
}

/// Class 5 lemma: When field compares do not refuse and `map_mutation` applies cleanly when `C` holds, Mutate atomically updates `key` via `apply_map_mutation` when `C` holds and leaves `store` unchanged when `C` is false.
pub proof fn lemma_class_mutate(
    store: Store,
    key: RawKey,
    field_compares: Seq<Compare>,
    map_mutation: MapMutation,
    commit_ts: Timestamp,
    other: RawKey,
)
    requires
        store_wf(store),
        commit_ts > store_last_ts(store),
        !(eval_compares(field_compares, store, commit_ts) matches ComparesEval::Refused(_)),
        eval_compares(field_compares, store, commit_ts) == ComparesEval::AllTrue
            ==> apply_map_mutation(visible_value(store, key, commit_ts), map_mutation).is_some(),
    ensures
        match eval_txn(schema_mutate(key, field_compares, map_mutation), store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, .. } => {
                (succeeded <==> eval_compares(field_compares, store, commit_ts)
                    == ComparesEval::AllTrue)
                    && (succeeded ==> (
                        after == apply_single_op(Op::MutateMap { key, map_mutation }, store, commit_ts).0
                        && visible_value(after, key, commit_ts)
                            == apply_map_mutation(visible_value(store, key, commit_ts), map_mutation)
                        && (other != key ==> visible_record(after, other, commit_ts)
                            == visible_record(store, other, commit_ts))
                    ))
                    && (!succeeded ==> after == store)
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    let txn = schema_mutate(key, field_compares, map_mutation);
    lemma_single_op_branch_unique(Op::MutateMap { key, map_mutation });
    lemma_empty_branch_valid(store, commit_ts);
    reveal_with_fuel(check_atomic_targets, 2);
    assert(txn.success.subrange(1, 1) =~= Seq::<Op>::empty());
    lemma_apply_ops_single(Op::MutateMap { key, map_mutation }, store, commit_ts);
    if eval_compares(field_compares, store, commit_ts) == ComparesEval::AllTrue {
        let next_val = apply_map_mutation(visible_value(store, key, commit_ts), map_mutation).unwrap();
        let after = apply_put_event(store, key, next_val, commit_ts);
        assert(after.events.drop_last() =~= store.events);
    }
}

/// Schema 6 (Delete): `C = [ModVersion(key) == expected_mod_ts]`, `S = [DeleteKey(key)]`, `F = []`.
pub open spec fn schema_delete(key: RawKey, expected_mod_ts: Timestamp) -> Txn {
    Txn {
        compares: seq![Compare::Point {
            key,
            target: CompareTarget::ModVersion {
                op: CompareOp::Equal,
                expected_ts: expected_mod_ts,
            },
        }],
        success: seq![Op::DeleteKey { key }],
        failure: Seq::empty(),
    }
}

/// Class 6 lemma: Delete never refuses, commits (`succeeded == true`) if and only if `key`'s mod version equals `expected_mod_ts`, and then makes `key` absent while preserving all other keys.
pub proof fn lemma_class_delete(
    store: Store,
    key: RawKey,
    expected_mod_ts: Timestamp,
    commit_ts: Timestamp,
    other: RawKey,
)
    requires
        store_wf(store),
        commit_ts > store_last_ts(store),
    ensures
        match eval_txn(schema_delete(key, expected_mod_ts), store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, .. } => {
                let cur_mod = match visible_record(store, key, commit_ts) {
                    Some(rec) => rec.mod_ts,
                    None => 0nat,
                };
                (succeeded <==> cur_mod == expected_mod_ts)
                    && (succeeded ==> (
                        after == apply_single_op(Op::DeleteKey { key }, store, commit_ts).0
                        && visible_record(after, key, commit_ts).is_none()
                        && (other != key ==> visible_record(after, other, commit_ts)
                            == visible_record(store, other, commit_ts))
                    ))
                    && (!succeeded ==> after == store)
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    let txn = schema_delete(key, expected_mod_ts);
    lemma_single_op_branch_unique(Op::DeleteKey { key });
    lemma_empty_branch_valid(store, commit_ts);
    lemma_metadata_compare_never_refuses(txn.compares[0], store, commit_ts);
    lemma_eval_compares_all_true_iff(txn.compares, store, commit_ts);
    lemma_check_atomic_targets_non_atomic(txn.success, store, commit_ts);
    lemma_apply_ops_single(Op::DeleteKey { key }, store, commit_ts);
    let cur_mod = match visible_record(store, key, commit_ts) {
        Some(rec) => rec.mod_ts,
        None => 0nat,
    };
    if cur_mod == expected_mod_ts {
        assert(eval_single_compare(txn.compares[0], store, commit_ts) == ComparesEval::AllTrue);
        let after = apply_single_op(Op::DeleteKey { key }, store, commit_ts).0;
        assert(after.events.drop_last() =~= store.events);
    } else {
        assert(eval_single_compare(txn.compares[0], store, commit_ts) == ComparesEval::SomeFalse);
    }
}

/// Schema 7 (Read-dependent write): read `op.reads` at `snapshot`, validate `UnchangedSince` over `op.reads`, and apply `f(reads)`.
pub open spec fn schema_read_dependent_write<Out>(
    op: StoreOp<Out>,
    store_s: Store,
    snapshot: Timestamp,
) -> (Txn, Out) {
    lower_optimistic_op(op, store_s, snapshot)
}

/// Every point or range read in `reads` has no effective change in `(snapshot, commit_ts]`.
pub open spec fn reads_unchanged_since(
    store: Store,
    reads: Seq<ReadReq>,
    snapshot: Timestamp,
    commit_ts: Timestamp,
) -> bool
    decreases reads.len(),
{
    if reads.len() == 0 {
        true
    } else {
        let range = match reads[0] {
            ReadReq::Point(k) => point_range(k),
            ReadReq::Range(r) => r,
        };
        events_unchanged_since(store.events, range, snapshot, commit_ts)
            && reads_unchanged_since(
                store,
                reads.subrange(1, reads.len() as int),
                snapshot,
                commit_ts,
            )
    }
}

/// Helper: when `snapshot >= store.watermark` and every read in `reads` is unchanged since `snapshot`, all generated `UnchangedSince` compares hold.
proof fn lemma_reads_unchanged_implies_compares_all_true(
    reads: Seq<ReadReq>,
    store: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        snapshot >= store.watermark,
        reads_unchanged_since(store, reads, snapshot, commit_ts),
    ensures
        eval_compares(unchanged_compares_for_reads(reads, snapshot), store, commit_ts) == ComparesEval::AllTrue,
    decreases reads.len(),
{
    if reads.len() > 0 {
        let rest = reads.subrange(1, reads.len() as int);
        let cmps = unchanged_compares_for_reads(reads, snapshot);
        let tail = unchanged_compares_for_reads(rest, snapshot);
        assert(cmps.subrange(1, cmps.len() as int) =~= tail);
        lemma_reads_unchanged_implies_compares_all_true(rest, store, snapshot, commit_ts);
    }
}

/// Class 7 lemma: Read-dependent write commits with the exact effect and output of atomic execution at `commit_ts` when `snapshot >= store_tau.watermark`, `op.reads` is unchanged since `snapshot` and its computed branch is valid, and leaves `store_tau` unchanged on conflict or refusal.
pub proof fn lemma_class_read_dependent_write<Out>(
    op: StoreOp<Out>,
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
    ensures
        ({
            let (txn, out_s) = schema_read_dependent_write(op, store_s, snapshot);
            (match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, responses } => {
                    (TxnExecResult::Committed { store: after, succeeded: true, responses }, out_s)
                        == run_op_atomically(op, store_tau, commit_ts)
                        && eval_read_reqs(op.reads, store_tau, commit_ts)
                            == eval_read_reqs(op.reads, store_s, snapshot)
                        && after
                            == apply_ops(
                                (op.compute)(eval_read_reqs(op.reads, store_s, snapshot)).0,
                                store_tau,
                                commit_ts,
                            )
                            .0
                }
                TxnExecResult::Committed { store: after, succeeded: false, .. }
                | TxnExecResult::Refused { store: after, .. } => after == store_tau,
            })
                && ((snapshot >= store_tau.watermark
                    && reads_unchanged_since(store_tau, op.reads, snapshot, commit_ts)
                    && check_unique_branch_writes(txn.success).is_none()
                    && check_atomic_targets(txn.success, store_tau, commit_ts).is_none())
                    ==> eval_txn(txn, store_tau, commit_ts) matches TxnExecResult::Committed {
                        succeeded: true,
                        ..
                    })
        }),
{
    lemma_optimistic_completeness(op, store_s, later, store_tau, snapshot, commit_ts);
    let (txn, _out_s) = schema_read_dependent_write(op, store_s, snapshot);
    lemma_empty_branch_valid(store_tau, commit_ts);
    if let TxnExecResult::Committed { succeeded: true, .. } = eval_txn(txn, store_tau, commit_ts) {
        lemma_unchanged_compares_imply_equal_reads(
            op.reads,
            store_s,
            later,
            store_tau,
            snapshot,
            commit_ts,
        );
    }
    if snapshot >= store_tau.watermark
        && reads_unchanged_since(store_tau, op.reads, snapshot, commit_ts)
        && check_unique_branch_writes(txn.success).is_none()
        && check_atomic_targets(txn.success, store_tau, commit_ts).is_none()
    {
        lemma_reads_unchanged_implies_compares_all_true(op.reads, store_tau, snapshot, commit_ts);
    }
}

/// Diagnostic failure-branch operation sequence reading `point_range(keys[i])` with limit 1 for each key in `keys`.
pub open spec fn point_diagnostic_read_ops(keys: Seq<RawKey>) -> Seq<Op> {
    Seq::new(
        keys.len(),
        |i: int| Op::RangeRead { range: point_range(keys[i]), limit: Some(1) },
    )
}

/// Helper characterizing a single `RangeRead(point_range(k), Some(1))` operation.
proof fn lemma_single_point_diagnostic_read(k: RawKey, store: Store, commit_ts: Timestamp)
    ensures
        ({
            let (after, resp) = apply_single_op(
                Op::RangeRead { range: point_range(k), limit: Some(1) },
                store,
                commit_ts,
            );
            after == store
                && match resp {
                    OpResponse::Range { entries, .. } => {
                        ((entries.len() > 0) <==> visible_record(store, k, commit_ts).is_some())
                            && (entries.len() > 0
                                ==> entries[0].1 == visible_record(store, k, commit_ts).unwrap())
                    }
                    _ => false,
                }
        }),
{
    lemma_scan_range_sound_and_complete(store.events, point_range(k), commit_ts, k);
    lemma_point_range_singleton(k, k);
    let scanned = scan_range(store, point_range(k), commit_ts);
    if visible_record(store, k, commit_ts).is_some() {
        assert(scan_entries_lookup(scanned, k) == visible_record(store, k, commit_ts));
        assert(scanned.len() > 0);
        let k0 = scanned[0].0;
        lemma_scan_range_sound_and_complete(store.events, point_range(k), commit_ts, k0);
        lemma_point_range_singleton(k, k0);
        assert(scan_entries_lookup(scanned, k0) == Some(scanned[0].1));
        assert(k0 == k);
        let limited = crate::txn::apply_scan_limit(scanned, Some(1)).0;
        assert(limited.len() == 1 && limited[0] == scanned[0]);
    } else {
        if scanned.len() > 0 {
            let k0 = scanned[0].0;
            lemma_scan_range_sound_and_complete(store.events, point_range(k), commit_ts, k0);
            lemma_point_range_singleton(k, k0);
            assert(scan_entries_lookup(scanned, k0) == Some(scanned[0].1));
            assert(k0 == k);
        }
        assert(scanned.len() == 0);
        assert(crate::txn::apply_scan_limit(scanned, Some(1)).0.len() == 0);
    }
}

/// Any diagnostic failure-branch `point_diagnostic_read_ops(keys)` passes branch checks, leaves `store` unchanged and reports each `visible_record(store, keys[i], commit_ts)`.
pub proof fn lemma_point_diagnostic_reads_branch(
    keys: Seq<RawKey>,
    store: Store,
    commit_ts: Timestamp,
)
    ensures
        ({
            let ops = point_diagnostic_read_ops(keys);
            let (after, resps) = apply_ops(ops, store, commit_ts);
            check_unique_branch_writes(ops).is_none()
                && check_atomic_targets(ops, store, commit_ts).is_none()
                 && after == store
                && resps.len() == keys.len()
                && forall|i: int|
                    0 <= i < keys.len() ==> match #[trigger] resps[i] {
                        OpResponse::Range { entries, .. } => {
                            ((entries.len() > 0)
                                <==> visible_record(store, keys[i], commit_ts).is_some())
                                && (entries.len() > 0
                                    ==> entries[0].1
                                        == visible_record(store, keys[i], commit_ts).unwrap())
                        }
                        _ => false,
                    }
        }),
    decreases keys.len(),
{
    let ops = point_diagnostic_read_ops(keys);
    assert(check_unique_branch_writes(ops).is_none()) by {
        assert forall|i: int, j: int|
            0 <= i < j < ops.len() implies !(op_point_write_key(#[trigger] ops[i]).is_some()
            && op_point_write_key(ops[i]) == op_point_write_key(#[trigger] ops[j])) by {}
        assert forall|i: int, j: int|
            0 <= i < ops.len() && 0 <= j < ops.len()
                && op_point_write_key(#[trigger] ops[i]).is_some() implies !match #[trigger] ops[j] {
            Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
            _ => false,
        } by {}
        assert forall|i: int, j: int|
            0 <= i < j < ops.len() implies !match (#[trigger] ops[i], #[trigger] ops[j]) {
                (Op::DeleteRange { range: r1 }, Op::DeleteRange { range: r2 }) => {
                    crate::txn::ranges_overlap(r1, r2)
                }
                _ => false,
            } by {}
    }
    lemma_check_atomic_targets_non_atomic(ops, store, commit_ts);
    if keys.len() == 0 {
        assert(ops =~= Seq::<Op>::empty());
    } else {
        let rest_keys = keys.subrange(1, keys.len() as int);
        assert(ops.subrange(1, ops.len() as int) =~= point_diagnostic_read_ops(rest_keys));
        lemma_single_point_diagnostic_read(keys[0], store, commit_ts);
        lemma_point_diagnostic_reads_branch(rest_keys, store, commit_ts);
        let (_, resps) = apply_ops(ops, store, commit_ts);
        let (_, rest_resps) = apply_ops(point_diagnostic_read_ops(rest_keys), store, commit_ts);
        assert forall|i: int| 0 <= i < keys.len() implies match #[trigger] resps[i] {
            OpResponse::Range { entries, .. } => {
                ((entries.len() > 0) <==> visible_record(store, keys[i], commit_ts).is_some())
                    && (entries.len() > 0
                        ==> entries[0].1 == visible_record(store, keys[i], commit_ts).unwrap())
            }
            _ => false,
        } by {
            if i > 0 {
                assert(resps[i] == rest_resps[i - 1]);
                assert(rest_keys[i - 1] == keys[i]);
            }
        }
    }
}

/// Helper: prepending non-refusing `guards` preserves any `Refused(r)` from `base_compares`.
proof fn lemma_non_refusing_guards_preserve_refusal(
    guards: Seq<Compare>,
    base_compares: Seq<Compare>,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        !(eval_compares(guards, store, commit_ts) matches ComparesEval::Refused(_)),
    ensures
        match eval_compares(guards + base_compares, store, commit_ts) {
            ComparesEval::Refused(r) => {
                eval_compares(base_compares, store, commit_ts) == ComparesEval::Refused(r)
            }
            _ => !(eval_compares(base_compares, store, commit_ts) matches ComparesEval::Refused(_)),
        },
    decreases guards.len(),
{
    if guards.len() == 0 {
        assert(guards + base_compares =~= base_compares);
    } else {
        let g_tail = guards.subrange(1, guards.len() as int);
        assert((guards + base_compares)[0] == guards[0]);
        assert((guards + base_compares).subrange(1, (guards + base_compares).len() as int)
            =~= g_tail + base_compares);
        lemma_non_refusing_guards_preserve_refusal(g_tail, base_compares, store, commit_ts);
    }
}

/// Helper: appending non-refusing `guards_post` preserves any `Refused(r)` from `base_compares`.
proof fn lemma_non_refusing_suffix_preserves_refusal(
    base_compares: Seq<Compare>,
    guards_post: Seq<Compare>,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        !(eval_compares(guards_post, store, commit_ts) matches ComparesEval::Refused(_)),
    ensures
        match eval_compares(base_compares + guards_post, store, commit_ts) {
            ComparesEval::Refused(r) => {
                eval_compares(base_compares, store, commit_ts) == ComparesEval::Refused(r)
            }
            _ => !(eval_compares(base_compares, store, commit_ts) matches ComparesEval::Refused(_)),
        },
    decreases base_compares.len(),
{
    if base_compares.len() == 0 {
        assert(base_compares + guards_post =~= guards_post);
    } else {
        let b_tail = base_compares.subrange(1, base_compares.len() as int);
        assert((base_compares + guards_post)[0] == base_compares[0]);
        assert((base_compares + guards_post).subrange(1, (base_compares + guards_post).len() as int)
            =~= b_tail + guards_post);
        lemma_non_refusing_suffix_preserves_refusal(b_tail, guards_post, store, commit_ts);
    }
}

/// Two-sided framing lemma for guarded class transactions: surrounding `base.compares` with non-refusing `guards_pre` and `guards_post` and adding a read-only `txn.failure` reduces `eval_txn(txn, ...)` directly to `eval_txn(base, ...)`.
pub proof fn lemma_bracketed_txn_refines(
    guards_pre: Seq<Compare>,
    base: Txn,
    guards_post: Seq<Compare>,
    txn: Txn,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        base.failure == Seq::<Op>::empty(),
        txn.compares == guards_pre + base.compares + guards_post,
        txn.success == base.success,
        check_unique_branch_writes(txn.failure).is_none(),
        check_atomic_targets(txn.failure, store, commit_ts).is_none(),
        apply_ops(txn.failure, store, commit_ts).0 == store,
        forall|i: int|
            0 <= i < guards_pre.len()
                ==> !(eval_single_compare(#[trigger] guards_pre[i], store, commit_ts)
                    matches ComparesEval::Refused(_)),
        forall|i: int|
            0 <= i < guards_post.len()
                ==> !(eval_single_compare(#[trigger] guards_post[i], store, commit_ts)
                    matches ComparesEval::Refused(_)),
    ensures
        match eval_txn(txn, store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded: true, responses } => {
                eval_compares(guards_pre, store, commit_ts) == ComparesEval::AllTrue
                    && eval_compares(guards_post, store, commit_ts) == ComparesEval::AllTrue
                    && (forall|i: int|
                        0 <= i < guards_pre.len()
                            ==> eval_single_compare(#[trigger] guards_pre[i], store, commit_ts)
                                == ComparesEval::AllTrue)
                    && (forall|i: int|
                        0 <= i < guards_post.len()
                            ==> eval_single_compare(#[trigger] guards_post[i], store, commit_ts)
                                == ComparesEval::AllTrue)
                    && eval_txn(base, store, commit_ts)
                        == (TxnExecResult::Committed {
                            store: after,
                            succeeded: true,
                            responses,
                        })
            }
            TxnExecResult::Committed { store: after, succeeded: false, responses } => {
                after == store
                    && responses == apply_ops(txn.failure, store, commit_ts).1
                    && !(eval_compares(guards_pre, store, commit_ts) == ComparesEval::AllTrue
                        && eval_compares(guards_post, store, commit_ts) == ComparesEval::AllTrue
                        && (eval_txn(base, store, commit_ts)
                            matches TxnExecResult::Committed { succeeded: true, .. }))
            }
            TxnExecResult::Refused { store: after, reason } => {
                after == store
                    && eval_txn(base, store, commit_ts)
                        == (TxnExecResult::Refused { store, reason })
            }
        },
{
    assert(txn.compares =~= guards_pre + (base.compares + guards_post));
    lemma_empty_branch_valid(store, commit_ts);
    lemma_eval_compares_all_true_iff(guards_pre, store, commit_ts);
    lemma_eval_compares_all_true_iff(guards_post, store, commit_ts);
    lemma_eval_compares_concat(base.compares, guards_post, store, commit_ts);
    lemma_eval_compares_concat(guards_pre, base.compares + guards_post, store, commit_ts);
    lemma_non_refusing_suffix_preserves_refusal(base.compares, guards_post, store, commit_ts);
    lemma_non_refusing_guards_preserve_refusal(
        guards_pre,
        base.compares + guards_post,
        store,
        commit_ts,
    );
}

/// Framing lemma for guarded class transactions: prepending non-refusing `guards` (such as catalog/description `ModVersion` checks) and an optional read-only failure branch `txn.failure` reduces `eval_txn(txn, ...)` directly to `eval_txn(base, ...)`.
pub proof fn lemma_guarded_txn_refines(
    guards: Seq<Compare>,
    base: Txn,
    txn: Txn,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        base.failure == Seq::<Op>::empty(),
        txn.compares == guards + base.compares,
        txn.success == base.success,
        check_unique_branch_writes(txn.failure).is_none(),
        check_atomic_targets(txn.failure, store, commit_ts).is_none(),
        apply_ops(txn.failure, store, commit_ts).0 == store,
        forall|i: int|
            0 <= i < guards.len()
                ==> !(eval_single_compare(#[trigger] guards[i], store, commit_ts)
                    matches ComparesEval::Refused(_)),
    ensures
        match eval_txn(txn, store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded: true, responses } => {
                eval_compares(guards, store, commit_ts) == ComparesEval::AllTrue
                    && (forall|i: int|
                        0 <= i < guards.len()
                            ==> eval_single_compare(#[trigger] guards[i], store, commit_ts)
                                == ComparesEval::AllTrue)
                    && eval_txn(base, store, commit_ts)
                        == (TxnExecResult::Committed {
                            store: after,
                            succeeded: true,
                            responses,
                        })
            }
            TxnExecResult::Committed { store: after, succeeded: false, responses } => {
                after == store
                    && responses == apply_ops(txn.failure, store, commit_ts).1
                    && !(eval_compares(guards, store, commit_ts) == ComparesEval::AllTrue
                        && (eval_txn(base, store, commit_ts)
                            matches TxnExecResult::Committed { succeeded: true, .. }))
            }
            TxnExecResult::Refused { store: after, reason } => {
                after == store
                    && eval_txn(base, store, commit_ts)
                        == (TxnExecResult::Refused { store, reason })
            }
        },
{
    assert(txn.compares =~= guards + base.compares + Seq::<Compare>::empty());
    lemma_bracketed_txn_refines(guards, base, Seq::empty(), txn, store, commit_ts);
}

/// Build a `StoreOp<()>` emitting pre-computed `writes` (guarded at commit by point/metadata compares).
pub open spec fn const_write_store_op(writes: Seq<Op>) -> StoreOp<()> {
    StoreOp { reads: Seq::empty(), compute: |_vals: Seq<ReadVal>| (writes, ()) }
}

/// Class 7 corollary for guarded multi-op/blind writes whose read set is protected by non-refusing `txn.compares`.
pub proof fn lemma_guarded_const_write_refines(
    txn: Txn,
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        check_unique_branch_writes(txn.success).is_none(),
        check_atomic_targets(txn.success, store_tau, commit_ts).is_none(),
        check_unique_branch_writes(txn.failure).is_none(),
        check_atomic_targets(txn.failure, store_tau, commit_ts).is_none(),
        apply_ops(txn.failure, store_tau, commit_ts).0 == store_tau,
        forall|i: int|
            0 <= i < txn.compares.len()
                ==> !(eval_single_compare(#[trigger] txn.compares[i], store_tau, commit_ts)
                    matches ComparesEval::Refused(_)),
    ensures
        match eval_txn(txn, store_tau, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, responses } => {
                (succeeded <==> eval_compares(txn.compares, store_tau, commit_ts)
                    == ComparesEval::AllTrue)
                    && (succeeded <==> forall|i: int|
                        0 <= i < txn.compares.len()
                            ==> eval_single_compare(#[trigger] txn.compares[i], store_tau, commit_ts)
                                == ComparesEval::AllTrue)
                    && (succeeded ==> (
                        after == apply_ops(txn.success, store_tau, commit_ts).0
                            && (TxnExecResult::Committed { store: after, succeeded: true, responses }, ())
                                == run_op_atomically(
                                    const_write_store_op(txn.success),
                                    store_tau,
                                    commit_ts,
                                )
                    ))
                    && (!succeeded ==> (
                        after == store_tau
                            && responses == apply_ops(txn.failure, store_tau, commit_ts).1
                    ))
            }
            TxnExecResult::Refused { .. } => false,
        },
{
    let op = const_write_store_op(txn.success);
    let (base, _) = schema_read_dependent_write(op, store_s, snapshot);
    assert(txn.compares =~= txn.compares + base.compares);
    lemma_eval_compares_all_true_iff(txn.compares, store_tau, commit_ts);
    lemma_guarded_txn_refines(txn.compares, base, txn, store_tau, commit_ts);
    lemma_class_read_dependent_write(op, store_s, later, store_tau, snapshot, commit_ts);
    if eval_compares(txn.compares, store_tau, commit_ts) == ComparesEval::AllTrue {
        assert(eval_compares(Seq::empty(), store_tau, commit_ts) == ComparesEval::AllTrue);
    }
}

/// Build a single-range Class 7 `StoreOp<Out>` scanning `range`.
pub open spec fn range_scan_store_op<Out>(
    range: KeyRange,
    from_scan: spec_fn(Seq<(RawKey, LiveRecord)>) -> (Seq<Op>, Out),
) -> StoreOp<Out> {
    StoreOp {
        reads: seq![ReadReq::Range(range)],
        compute: |vals: Seq<ReadVal>|
            match vals[0] {
                ReadVal::Range(entries) => from_scan(entries),
                _ => (Seq::empty(), arbitrary()),
            },
    }
}

/// Class 7 corollary for single-range scan writes surrounded by non-refusing `guards_pre` and `guards_post`.
pub proof fn lemma_guarded_range_scan_write_refines<Out>(
    range: KeyRange,
    from_scan: spec_fn(Seq<(RawKey, LiveRecord)>) -> (Seq<Op>, Out),
    guards_pre: Seq<Compare>,
    guards_post: Seq<Compare>,
    txn: Txn,
    store_s: Store,
    later: Seq<StoreEvent>,
    store_tau: Store,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        store_wf(store_tau),
        store_tau.events == store_s.events + later,
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snapshot,
        snapshot <= commit_ts,
        txn.compares == guards_pre + seq![Compare::UnchangedSince { range, snapshot }] + guards_post,
        txn.success == from_scan(scan_range(store_s, range, snapshot)).0,
        check_unique_branch_writes(txn.failure).is_none(),
        check_atomic_targets(txn.failure, store_tau, commit_ts).is_none(),
        apply_ops(txn.failure, store_tau, commit_ts).0 == store_tau,
        forall|i: int|
            0 <= i < guards_pre.len()
                ==> !(eval_single_compare(#[trigger] guards_pre[i], store_tau, commit_ts)
                    matches ComparesEval::Refused(_)),
        forall|i: int|
            0 <= i < guards_post.len()
                ==> !(eval_single_compare(#[trigger] guards_post[i], store_tau, commit_ts)
                    matches ComparesEval::Refused(_)),
    ensures
        ({
            let op = range_scan_store_op(range, from_scan);
            let out_s = from_scan(scan_range(store_s, range, snapshot)).1;
            match eval_txn(txn, store_tau, commit_ts) {
                TxnExecResult::Committed { store: after, succeeded: true, responses } => {
                    eval_compares(guards_pre, store_tau, commit_ts) == ComparesEval::AllTrue
                        && eval_compares(guards_post, store_tau, commit_ts) == ComparesEval::AllTrue
                        && (forall|i: int|
                            0 <= i < guards_pre.len()
                                ==> eval_single_compare(
                                    #[trigger] guards_pre[i],
                                    store_tau,
                                    commit_ts,
                                ) == ComparesEval::AllTrue)
                        && (forall|i: int|
                            0 <= i < guards_post.len()
                                ==> eval_single_compare(
                                    #[trigger] guards_post[i],
                                    store_tau,
                                    commit_ts,
                                ) == ComparesEval::AllTrue)
                        && scan_range(store_tau, range, commit_ts)
                            == scan_range(store_s, range, snapshot)
                        && after == apply_ops(txn.success, store_tau, commit_ts).0
                        && (TxnExecResult::Committed { store: after, succeeded: true, responses }, out_s)
                            == run_op_atomically(op, store_tau, commit_ts)
                }
                TxnExecResult::Committed { store: after, succeeded: false, responses } => {
                    after == store_tau && responses == apply_ops(txn.failure, store_tau, commit_ts).1
                }
                TxnExecResult::Refused { store: after, .. } => after == store_tau,
            }
        }),
{
    let op = range_scan_store_op(range, from_scan);
    let empty_reqs = Seq::<ReadReq>::empty();
    assert(op.reads.subrange(1, 1) =~= empty_reqs);
    assert(unchanged_compares_for_reads(empty_reqs, snapshot) == Seq::<Compare>::empty());
    assert(eval_read_reqs(empty_reqs, store_s, snapshot) == Seq::<ReadVal>::empty());
    assert(eval_read_reqs(empty_reqs, store_tau, commit_ts) == Seq::<ReadVal>::empty());
    assert(unchanged_compares_for_reads(op.reads, snapshot)
        =~= seq![Compare::UnchangedSince { range, snapshot }]);
    assert(eval_read_reqs(op.reads, store_s, snapshot)
        =~= seq![ReadVal::Range(scan_range(store_s, range, snapshot))]);
    assert(eval_read_reqs(op.reads, store_tau, commit_ts)
        =~= seq![ReadVal::Range(scan_range(store_tau, range, commit_ts))]);
    let (base, _) = schema_read_dependent_write(op, store_s, snapshot);
    lemma_bracketed_txn_refines(guards_pre, base, guards_post, txn, store_tau, commit_ts);
    lemma_class_read_dependent_write(op, store_s, later, store_tau, snapshot, commit_ts);
    if let TxnExecResult::Committed { succeeded: true, .. } = eval_txn(txn, store_tau, commit_ts) {
        assert(eval_read_reqs(op.reads, store_tau, commit_ts)[0]
            == eval_read_reqs(op.reads, store_s, snapshot)[0]);
    }
}

/// Every record written or preserved by `apply_ops` at `t1` persists unchanged to any `t2 >= t1` before further writes.
pub proof fn lemma_apply_ops_persists_to_later_ts(
    ops: Seq<Op>,
    store: Store,
    key: RawKey,
    t1: Timestamp,
    t2: Timestamp,
)
    requires
        store_wf(store),
        t1 > store_last_ts(store),
        t1 <= t2,
    ensures
        visible_record(apply_ops(ops, store, t1).0, key, t2)
            == visible_record(apply_ops(ops, store, t1).0, key, t1),
{
    let after = apply_ops(ops, store, t1).0;
    crate::txn::lemma_apply_ops_wf_and_ts(ops, store, t1);
    let added = choose|added: Seq<StoreEvent>|
        after.events == store.events + added
            && forall|i: int| 0 <= i < added.len() ==> (#[trigger] added[i]).ts == t1;
    if after.events.len() > 0 {
        if added.len() > 0 {
            assert(after.events.last() == added[added.len() - 1]);
        } else {
            assert(after.events =~= store.events);
        }
    }
    lemma_visible_at_capped_at_last_ts(after.events, key, t1, t2);
}

// ============================================================================
// 5. Lowering Functor Laws (Specification 07)
// ============================================================================

/// Identity transaction `(C = [], S = [], F = [])`.
pub open spec fn identity_txn() -> Txn {
    Txn { compares: Seq::empty(), success: Seq::empty(), failure: Seq::empty() }
}

/// Functor identity law: `L_D(identity)` is the empty transaction, which always commits with `store` unchanged.
pub proof fn lemma_functor_identity(store: Store, commit_ts: Timestamp)
    ensures
        eval_txn(identity_txn(), store, commit_ts) == (TxnExecResult::Committed {
            store,
            succeeded: true,
            responses: Seq::empty(),
        }),
{
    lemma_empty_branch_valid(store, commit_ts);
}

/// Buffered point write (`Some(v)` for Put, `None` for DeleteKey) inside an interactive transaction.
pub struct BufferedWrite {
    pub key: RawKey,
    pub val: Option<Value>,
}

/// Lookup the newest buffered write for `key`, if any, in an interactive write buffer.
pub open spec fn buffer_lookup(buf: Seq<BufferedWrite>, key: RawKey) -> Option<Option<Value>>
    decreases buf.len(),
{
    if buf.len() == 0 {
        None
    } else if buf.last().key == key {
        Some(buf.last().val)
    } else {
        buffer_lookup(buf.drop_last(), key)
    }
}

/// Read `key` at `snapshot` overlaid with `buf` (`spec/08` Interactive Transactions step 2).
pub open spec fn read_with_buffer(
    store: Store,
    buf: Seq<BufferedWrite>,
    key: RawKey,
    snapshot: Timestamp,
) -> Option<Value> {
    match buffer_lookup(buf, key) {
        Some(buffered) => buffered,
        None => visible_value(store, key, snapshot),
    }
}

/// Convert a single `BufferedWrite` into its core `Op`.
pub open spec fn buffered_write_to_op(w: BufferedWrite) -> Op {
    match w.val {
        Some(v) => Op::Put { key: w.key, value: v },
        None => Op::DeleteKey { key: w.key },
    }
}

/// Insert or replace `w` in a deduplicated buffer so each key appears at most once (`spec/08` single-write-per-key rule).
pub open spec fn merge_write_into_buffer(
    buf: Seq<BufferedWrite>,
    w: BufferedWrite,
) -> Seq<BufferedWrite>
    decreases buf.len(),
{
    if buf.len() == 0 {
        seq![w]
    } else if buf[0].key == w.key {
        seq![w] + buf.subrange(1, buf.len() as int)
    } else {
        seq![buf[0]] + merge_write_into_buffer(buf.subrange(1, buf.len() as int), w)
    }
}

/// Merge a sequence of writes `ws` into `buf` in order.
pub open spec fn merge_writes(
    buf: Seq<BufferedWrite>,
    ws: Seq<BufferedWrite>,
) -> Seq<BufferedWrite>
    decreases ws.len(),
{
    if ws.len() == 0 {
        buf
    } else {
        merge_writes(merge_write_into_buffer(buf, ws[0]), ws.subrange(1, ws.len() as int))
    }
}

/// Materialize a deduplicated write buffer into a `Seq<Op>`.
pub open spec fn buffer_to_ops(buf: Seq<BufferedWrite>) -> Seq<Op>
    decreases buf.len(),
{
    if buf.len() == 0 {
        Seq::empty()
    } else {
        seq![buffered_write_to_op(buf[0])] + buffer_to_ops(buf.subrange(1, buf.len() as int))
    }
}

/// Apply a sequence of point writes sequentially as atomic transactions at `ts1` and `ts2` for composition comparison.
pub open spec fn apply_buffered_writes_to_store(
    buf: Seq<BufferedWrite>,
    store: Store,
    commit_ts: Timestamp,
) -> Store {
    apply_ops(buffer_to_ops(buf), store, commit_ts).0
}

/// Whether `buf` has pairwise distinct keys.
pub open spec fn buffer_keys_unique(buf: Seq<BufferedWrite>) -> bool {
    forall|i: int, j: int|
        0 <= i < j < buf.len() ==> (#[trigger] buf[i]).key != (#[trigger] buf[j]).key
}

/// Applying a unique-key buffer at `commit_ts` makes `visible_value` equal `read_with_buffer` on every key.
pub proof fn lemma_apply_unique_buffer_matches_overlay(
    buf: Seq<BufferedWrite>,
    store: Store,
    commit_ts: Timestamp,
    probe: RawKey,
)
    requires
        store_wf(store),
        commit_ts > 0,
        commit_ts >= store_last_ts(store),
        buffer_keys_unique(buf),
    ensures
        visible_value(apply_buffered_writes_to_store(buf, store, commit_ts), probe, commit_ts)
            == read_with_buffer(store, buf, probe, commit_ts),
    decreases buf.len(),
{
    if buf.len() == 0 {
        assert(buffer_to_ops(buf) =~= Seq::<Op>::empty());
    } else {
        let head = buf[0];
        let rest = buf.subrange(1, buf.len() as int);
        let ops = buffer_to_ops(buf);
        assert(ops[0] == buffered_write_to_op(head));
        assert(ops.subrange(1, ops.len() as int) =~= buffer_to_ops(rest));

        let mid = apply_single_op(buffered_write_to_op(head), store, commit_ts).0;
        assert(mid.events.drop_last() =~= store.events);
        assert(visible_value(mid, head.key, commit_ts) == head.val);
        if probe != head.key {
            assert(visible_value(mid, probe, commit_ts) == visible_value(store, probe, commit_ts));
        }

        crate::txn::lemma_apply_ops_wf_and_ts(seq![buffered_write_to_op(head)], store, commit_ts);
        lemma_apply_ops_single(buffered_write_to_op(head), store, commit_ts);
        if mid.events.len() > 0 {
            assert(mid.events.last().ts == commit_ts);
        }

        assert(buffer_keys_unique(rest)) by {
            assert forall|i: int, j: int|
                0 <= i < j < rest.len() implies (#[trigger] rest[i]).key != (#[trigger] rest[j]).key by {
                assert(rest[i] == buf[i + 1]);
                assert(rest[j] == buf[j + 1]);
            }
        }
        lemma_apply_unique_buffer_matches_overlay(rest, mid, commit_ts, probe);
        lemma_unique_buffer_lookup_split(buf, probe);
        if probe == head.key {
            assert forall|i: int| 0 <= i < rest.len() implies (#[trigger] rest[i]).key != head.key by {
                assert(rest[i] == buf[i + 1]);
                assert(buf[0].key != buf[i + 1].key);
            }
            lemma_buffer_lookup_none_when_absent(rest, head.key);
        }
    }
}

/// Lookup in `buf` with unique keys checks `rest` first, falling back to `buf[0]`.
proof fn lemma_unique_buffer_lookup_split(buf: Seq<BufferedWrite>, probe: RawKey)
    requires
        buf.len() > 0,
        buffer_keys_unique(buf),
    ensures
        buffer_lookup(buf, probe) == match buffer_lookup(buf.subrange(1, buf.len() as int), probe) {
            Some(v) => Some(v),
            None => if buf[0].key == probe { Some(buf[0].val) } else { None },
        },
    decreases buf.len(),
{
    let rest = buf.subrange(1, buf.len() as int);
    if buf.len() == 1 {
        assert(rest =~= Seq::<BufferedWrite>::empty());
        assert(buf.drop_last() =~= Seq::<BufferedWrite>::empty());
    } else {
        assert(rest.last() == buf.last());
        let init = buf.drop_last();
        assert(rest.drop_last() =~= init.subrange(1, init.len() as int));
        assert(init[0] == buf[0]);
        assert(buffer_keys_unique(init)) by {
            assert forall|i: int, j: int|
                0 <= i < j < init.len() implies (#[trigger] init[i]).key != (#[trigger] init[j]).key by {
                assert(init[i] == buf[i]);
                assert(init[j] == buf[j]);
            }
        }
        if buf.last().key != probe {
            lemma_unique_buffer_lookup_split(init, probe);
        }
    }
}

/// `buffer_lookup` returns `None` when `key` is absent from `buf`.
proof fn lemma_buffer_lookup_none_when_absent(buf: Seq<BufferedWrite>, key: RawKey)
    requires
        forall|i: int| 0 <= i < buf.len() ==> (#[trigger] buf[i]).key != key,
    ensures
        buffer_lookup(buf, key).is_none(),
    decreases buf.len(),
{
    if buf.len() > 0 {
        assert(buf[buf.len() - 1].key != key);
        let init = buf.drop_last();
        assert forall|i: int| 0 <= i < init.len() implies (#[trigger] init[i]).key != key by {
            assert(init[i] == buf[i]);
        }
        lemma_buffer_lookup_none_when_absent(init, key);
    }
}

/// `merge_write_into_buffer` preserves `buffer_keys_unique` and updates `buffer_lookup` as shadowing `w`.
proof fn lemma_merge_write_into_buffer_spec(
    buf: Seq<BufferedWrite>,
    w: BufferedWrite,
    probe: RawKey,
)
    requires
        buffer_keys_unique(buf),
    ensures
        buffer_keys_unique(merge_write_into_buffer(buf, w)),
        buffer_lookup(merge_write_into_buffer(buf, w), probe) == if probe == w.key {
            Some(w.val)
        } else {
            buffer_lookup(buf, probe)
        },
    decreases buf.len(),
{
    reveal_with_fuel(buffer_lookup, 2);
    let out = merge_write_into_buffer(buf, w);
    if buf.len() == 0 {
        assert(out.drop_last() =~= Seq::<BufferedWrite>::empty());
    } else if buf[0].key == w.key {
        let rest = buf.subrange(1, buf.len() as int);
        assert forall|i: int, j: int|
            0 <= i < j < out.len() implies (#[trigger] out[i]).key != (#[trigger] out[j]).key by {
            if i == 0 {
                assert(out[0].key == buf[0].key);
                assert(out[j] == buf[j]);
            } else {
                assert(out[i] == buf[i]);
                assert(out[j] == buf[j]);
            }
        }
        lemma_unique_buffer_lookup_split(buf, probe);
        lemma_unique_buffer_lookup_split(out, probe);
        assert(out.subrange(1, out.len() as int) =~= rest);
        if probe == w.key {
            assert forall|i: int| 0 <= i < rest.len() implies (#[trigger] rest[i]).key != w.key by {
                assert(rest[i] == buf[i + 1]);
                assert(buf[0].key != buf[i + 1].key);
            }
            lemma_buffer_lookup_none_when_absent(rest, probe);
        }
    } else {
        let rest = buf.subrange(1, buf.len() as int);
        assert(buffer_keys_unique(rest)) by {
            assert forall|i: int, j: int|
                0 <= i < j < rest.len() implies (#[trigger] rest[i]).key != (#[trigger] rest[j]).key by {
                assert(rest[i] == buf[i + 1]);
                assert(rest[j] == buf[j + 1]);
            }
        }
        lemma_merge_write_into_buffer_spec(rest, w, probe);
        let tail = merge_write_into_buffer(rest, w);
        lemma_merge_keys_subset(rest, w);
        assert forall|i: int, j: int|
            0 <= i < j < out.len() implies (#[trigger] out[i]).key != (#[trigger] out[j]).key by {
            if i == 0 {
                assert(out[j] == tail[j - 1]);
                if tail[j - 1].key != w.key {
                    let mr = choose|mr: int| #![auto] 0 <= mr < rest.len() && rest[mr].key == tail[j - 1].key;
                    assert(buf[mr + 1] == rest[mr]);
                    assert(buf[0].key != buf[mr + 1].key);
                }
            } else {
                assert(out[i] == tail[i - 1]);
                assert(out[j] == tail[j - 1]);
            }
        }
        lemma_unique_buffer_lookup_split(buf, probe);
        lemma_unique_buffer_lookup_split(out, probe);
        assert(out.subrange(1, out.len() as int) =~= tail);
    }
}

/// Every key in `merge_write_into_buffer(buf, w)` is either `w.key` or an existing key in `buf`.
proof fn lemma_merge_keys_subset(buf: Seq<BufferedWrite>, w: BufferedWrite)
    ensures
        forall|k: int|
            0 <= k < merge_write_into_buffer(buf, w).len() ==> (
                (#[trigger] merge_write_into_buffer(buf, w)[k]).key == w.key
                    || exists|m: int| #![auto] 0 <= m < buf.len() && buf[m].key == merge_write_into_buffer(buf, w)[k].key
            ),
    decreases buf.len(),
{
    let out = merge_write_into_buffer(buf, w);
    if buf.len() == 0 {
    } else if buf[0].key == w.key {
        assert forall|k: int| 0 <= k < out.len() implies (
            (#[trigger] out[k]).key == w.key
                || exists|m: int| #![auto] 0 <= m < buf.len() && buf[m].key == out[k].key
        ) by {
            if k > 0 {
                assert(out[k] == buf[k]);
            }
        }
    } else {
        let rest = buf.subrange(1, buf.len() as int);
        lemma_merge_keys_subset(rest, w);
        let tail = merge_write_into_buffer(rest, w);
        assert forall|k: int| 0 <= k < out.len() implies (
            (#[trigger] out[k]).key == w.key
                || exists|m: int| #![auto] 0 <= m < buf.len() && buf[m].key == out[k].key
        ) by {
            if k == 0 {
                assert(out[0] == buf[0]);
            } else {
                assert(out[k] == tail[k - 1]);
                if tail[k - 1].key != w.key {
                    let mr = choose|mr: int| #![auto] 0 <= mr < rest.len() && rest[mr].key == tail[k - 1].key;
                    assert(buf[mr + 1].key == tail[k - 1].key);
                }
            }
        }
    }
}

/// `merge_writes` preserves `buffer_keys_unique` and matches sequential `buffer_lookup` shadowing (`ws` over `buf`).
proof fn lemma_merge_writes_spec(
    buf: Seq<BufferedWrite>,
    ws: Seq<BufferedWrite>,
    probe: RawKey,
)
    requires
        buffer_keys_unique(buf),
    ensures
        buffer_keys_unique(merge_writes(buf, ws)),
        buffer_lookup(merge_writes(buf, ws), probe) == match buffer_lookup(ws, probe) {
            Some(v) => Some(v),
            None => buffer_lookup(buf, probe),
        },
    decreases ws.len(),
{
    if ws.len() == 0 {
    } else {
        let mid = merge_write_into_buffer(buf, ws[0]);
        let rest = ws.subrange(1, ws.len() as int);
        lemma_merge_write_into_buffer_spec(buf, ws[0], probe);
        lemma_merge_writes_spec(mid, rest, probe);
        lemma_buffer_lookup_head_tail(ws, probe);
    }
}

/// General `buffer_lookup` split into tail lookup first, then `ws[0]` (without uniqueness assumption on `ws`).
proof fn lemma_buffer_lookup_head_tail(ws: Seq<BufferedWrite>, probe: RawKey)
    requires
        ws.len() > 0,
    ensures
        buffer_lookup(ws, probe) == match buffer_lookup(ws.subrange(1, ws.len() as int), probe) {
            Some(v) => Some(v),
            None => if ws[0].key == probe { Some(ws[0].val) } else { None },
        },
    decreases ws.len(),
{
    let rest = ws.subrange(1, ws.len() as int);
    if ws.len() == 1 {
        assert(rest =~= Seq::<BufferedWrite>::empty());
        assert(ws.drop_last() =~= Seq::<BufferedWrite>::empty());
    } else {
        assert(rest.last() == ws.last());
        let init = ws.drop_last();
        assert(rest.drop_last() =~= init.subrange(1, init.len() as int));
        assert(init[0] == ws[0]);
        if ws.last().key != probe {
            lemma_buffer_lookup_head_tail(init, probe);
        }
    }
}

/// Interactive buffered write-overlay equivalence for visible values (`create_ts` and `version_count` reflect single-commit semantics): buffering `wf` so `g` reads `read_key_g` through the overlay and applying `merge_writes(buf_f, wg)` at `commit_ts` produces the same visible value on every key as applying `wf` at `t1` and `wg` at `t2`.
pub proof fn lemma_buffered_point_write_overlay_value_equivalence(
    store: Store,
    wf: Seq<BufferedWrite>,
    read_key_g: RawKey,
    compute_wg: spec_fn(Option<Value>) -> Seq<BufferedWrite>,
    t1: Timestamp,
    t2: Timestamp,
    commit_ts: Timestamp,
    probe: RawKey,
)
    requires
        store_wf(store),
        t1 > store_last_ts(store),
        t2 > t1,
        commit_ts > store_last_ts(store),
    ensures
        ({
            let buf_f = merge_writes(Seq::empty(), wf);
            let g_input_interactive = read_with_buffer(store, buf_f, read_key_g, commit_ts);
            let wg_interactive = compute_wg(g_input_interactive);
            let combined_buf = merge_writes(buf_f, wg_interactive);
            let interactive_store = apply_buffered_writes_to_store(combined_buf, store, commit_ts);

            let store_after_f = apply_buffered_writes_to_store(buf_f, store, t1);
            let g_input_seq = visible_value(store_after_f, read_key_g, t1);
            let buf_g_seq = merge_writes(Seq::empty(), compute_wg(g_input_seq));
            let sequential_store = apply_buffered_writes_to_store(buf_g_seq, store_after_f, t2);

            g_input_interactive == g_input_seq
                && visible_value(interactive_store, probe, commit_ts)
                    == visible_value(sequential_store, probe, t2)
        }),
{
    let empty = Seq::<BufferedWrite>::empty();
    assert(buffer_keys_unique(empty));
    lemma_merge_writes_spec(empty, wf, read_key_g);
    lemma_merge_writes_spec(empty, wf, probe);
    let buf_f = merge_writes(empty, wf);

    let last = store_last_ts(store);
    lemma_visible_at_capped_at_last_ts(store.events, read_key_g, last, t1);
    lemma_visible_at_capped_at_last_ts(store.events, read_key_g, last, commit_ts);
    lemma_visible_at_capped_at_last_ts(store.events, probe, last, t1);
    lemma_visible_at_capped_at_last_ts(store.events, probe, last, commit_ts);
    assert(visible_value(store, read_key_g, t1) == visible_value(store, read_key_g, commit_ts));

    lemma_apply_unique_buffer_matches_overlay(buf_f, store, t1, read_key_g);
    lemma_apply_unique_buffer_matches_overlay(buf_f, store, t1, probe);
    let store_after_f = apply_buffered_writes_to_store(buf_f, store, t1);

    let g_in = read_with_buffer(store, buf_f, read_key_g, commit_ts);
    assert(g_in == read_with_buffer(store, buf_f, read_key_g, t1));
    assert(visible_value(store_after_f, read_key_g, t1) == g_in);

    let wg = compute_wg(g_in);
    let combined_buf = merge_writes(buf_f, wg);
    lemma_merge_writes_spec(buf_f, wg, probe);
    lemma_apply_unique_buffer_matches_overlay(combined_buf, store, commit_ts, probe);

    crate::txn::lemma_apply_ops_wf_and_ts(buffer_to_ops(buf_f), store, t1);
    lemma_apply_ops_persists_to_later_ts(buffer_to_ops(buf_f), store, probe, t1, t2);

    let buf_g_seq = merge_writes(empty, wg);
    lemma_merge_writes_spec(empty, wg, probe);
    lemma_apply_unique_buffer_matches_overlay(buf_g_seq, store_after_f, t2, probe);
}

} // verus!
