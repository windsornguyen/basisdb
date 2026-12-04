//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Multi-version store state, compare-and-branch transactions and determinism
//! proofs from specifications 01, 07 and 08.

use crate::value::{
    bytes_lt, compare_at_path, compare_values, lemma_bytes_lt_asymmetric,
    lemma_bytes_lt_irreflexive, lemma_bytes_lt_transitive, lemma_bytes_lt_trichotomy,
    map_keys_sorted, map_lookup, CompareOp, CompareOutcome, PathSeg, Value, ValueKind,
};
use vstd::prelude::*;

verus! {

/// Encoded store key bytes ordered bytewise.
pub type RawKey = Seq<u8>;

/// Monotonic commit or snapshot timestamp, with zero reserved for absent metadata.
pub type Timestamp = nat;

/// One endpoint of a key interval.
pub enum KeyBound {
    Unbounded,
    Included(RawKey),
    Excluded(RawKey),
}

/// Key interval covered by a range scan, range compare, range delete or unchanged-since check.
pub struct KeyRange {
    pub start: KeyBound,
    pub end: KeyBound,
}

/// Live MVCC record holding a core value and its creation, modification and version-count metadata.
pub struct LiveRecord {
    pub value: Value,
    pub create_ts: Timestamp,
    pub mod_ts: Timestamp,
    pub version_count: nat,
}

/// One committed MVCC mutation recorded in timestamp order.
pub enum StoreEventKind {
    Put { key: RawKey, record: LiveRecord },
    Tombstone { key: RawKey },
    RangeTombstone { range: KeyRange },
}

/// Timestamped entry in a range's committed version history.
pub struct StoreEvent {
    pub ts: Timestamp,
    pub kind: StoreEventKind,
}

/// Replicated store state mapping keys to versioned records above a compaction watermark.
pub struct Store {
    pub events: Seq<StoreEvent>,
    pub watermark: Timestamp,
}

/// Target tested by a point or range compare.
pub enum CompareTarget {
    Value { op: CompareOp, expected: Value },
    Field { path: Seq<PathSeg>, op: CompareOp, expected: Value },
    CreateVersion { op: CompareOp, expected_ts: Timestamp },
    ModVersion { op: CompareOp, expected_ts: Timestamp },
    VersionCount { op: CompareOp, expected_count: nat },
}

/// Precondition compare in a transaction.
pub enum Compare {
    Point { key: RawKey, target: CompareTarget },
    Range { range: KeyRange, target: CompareTarget },
    UnchangedSince { range: KeyRange, snapshot: Timestamp },
}

/// Associative or size-bounded byte mutation from specification 01.
pub enum ByteMutation {
    AddWrapping { width: nat },
    MaxUnsigned { width: nat },
    MinUnsigned { width: nat },
    AppendIfFits { limit: nat },
}

/// Atomic field mutation on a map value for the Mutate operation class.
pub enum MapMutation {
    SetField { field: Seq<u8>, value: Value },
    RemoveField { field: Seq<u8> },
    AddIntField { field: Seq<u8>, delta: int },
}

/// One operation inside a transaction branch.
pub enum Op {
    Put { key: RawKey, value: Value },
    DeleteKey { key: RawKey },
    DeleteRange { range: KeyRange },
    AtomicBytes { key: RawKey, byte_mutation: ByteMutation, param: Seq<u8> },
    MutateMap { key: RawKey, map_mutation: MapMutation },
    RangeRead { range: KeyRange, limit: Option<nat> },
}

/// Response returned by one branch operation in position order.
pub enum OpResponse {
    Put,
    Delete { deleted: nat },
    Atomic,
    Range { entries: Seq<(RawKey, LiveRecord)>, more: bool },
}

/// Typed refusal aborting a transaction before any write applies.
pub enum TxnRefusal {
    UnorderedCompare { left: ValueKind, right: ValueKind },
    Compacted { snapshot: Timestamp, watermark: Timestamp },
    DuplicateBranchWrite { key: RawKey },
    InvalidAtomicTarget { key: RawKey },
}

/// Compare-and-branch transaction `(C, S, F)`.
pub struct Txn {
    pub compares: Seq<Compare>,
    pub success: Seq<Op>,
    pub failure: Seq<Op>,
}

/// Three-way evaluation result of a transaction's compare list.
pub enum ComparesEval {
    AllTrue,
    SomeFalse,
    Refused(TxnRefusal),
}

/// Full outcome of applying a transaction at a commit timestamp.
pub enum TxnExecResult {
    Committed { store: Store, succeeded: bool, responses: Seq<OpResponse> },
    Refused { store: Store, reason: TxnRefusal },
}

// ============================================================================
// 1. Key Ranges and Sorted Map Helpers
// ============================================================================

/// Single-key closed interval `[key, key]`.
pub open spec fn point_range(key: RawKey) -> KeyRange {
    KeyRange { start: KeyBound::Included(key), end: KeyBound::Included(key) }
}

/// Half-open byte interval `[start, end)`.
pub open spec fn half_open_range(start: RawKey, end: RawKey) -> KeyRange {
    KeyRange { start: KeyBound::Included(start), end: KeyBound::Excluded(end) }
}

/// Unbounded interval covering every key in the store.
pub open spec fn all_keys_range() -> KeyRange {
    KeyRange { start: KeyBound::Unbounded, end: KeyBound::Unbounded }
}

/// Whether `key` satisfies the lower bound of a key interval.
pub open spec fn key_above_lower(key: RawKey, bound: KeyBound) -> bool {
    match bound {
        KeyBound::Unbounded => true,
        KeyBound::Included(lo) => key == lo || bytes_lt(lo, key),
        KeyBound::Excluded(lo) => bytes_lt(lo, key),
    }
}

/// Whether `key` satisfies the upper bound of a key interval.
pub open spec fn key_below_upper(key: RawKey, bound: KeyBound) -> bool {
    match bound {
        KeyBound::Unbounded => true,
        KeyBound::Included(hi) => key == hi || bytes_lt(key, hi),
        KeyBound::Excluded(hi) => bytes_lt(key, hi),
    }
}

/// Whether `key` lies inside `range`.
pub open spec fn key_in_range(key: RawKey, range: KeyRange) -> bool {
    key_above_lower(key, range.start) && key_below_upper(key, range.end)
}

/// A point range `[k, k]` contains `other` if and only if `other == k`.
pub proof fn lemma_point_range_singleton(k: RawKey, other: RawKey)
    ensures
        key_in_range(other, point_range(k)) <==> (other == k),
{
    if other == k {
        lemma_bytes_lt_irreflexive(k);
    } else if bytes_lt(k, other) && bytes_lt(other, k) {
        lemma_bytes_lt_asymmetric(k, other);
    }
}

/// Insert or replace `field -> val` in a strictly sorted map entry sequence.
pub open spec fn map_put_sorted(
    entries: Seq<(Seq<u8>, Value)>,
    field: Seq<u8>,
    val: Value,
) -> Seq<(Seq<u8>, Value)>
    decreases entries.len(),
{
    if entries.len() == 0 {
        seq![(field, val)]
    } else if entries[0].0 == field {
        seq![(field, val)] + entries.subrange(1, entries.len() as int)
    } else if bytes_lt(field, entries[0].0) {
        seq![(field, val)] + entries
    } else {
        seq![entries[0]] + map_put_sorted(entries.subrange(1, entries.len() as int), field, val)
    }
}

/// Remove `field` from a map entry sequence if present.
pub open spec fn map_remove_sorted(
    entries: Seq<(Seq<u8>, Value)>,
    field: Seq<u8>,
) -> Seq<(Seq<u8>, Value)>
    decreases entries.len(),
{
    if entries.len() == 0 {
        Seq::empty()
    } else if entries[0].0 == field {
        entries.subrange(1, entries.len() as int)
    } else {
        seq![entries[0]] + map_remove_sorted(entries.subrange(1, entries.len() as int), field)
    }
}

/// Lookup after `map_put_sorted` returns the new value on `field` and preserves every other key.
pub proof fn lemma_map_lookup_put_sorted(
    entries: Seq<(Seq<u8>, Value)>,
    field: Seq<u8>,
    val: Value,
    query: Seq<u8>,
)
    requires
        forall|i: int, j: int|
            0 <= i < j < entries.len() ==> bytes_lt(#[trigger] entries[i].0, #[trigger] entries[j].0),
    ensures
        map_lookup(map_put_sorted(entries, field, val), query) == if query == field {
            Some(val)
        } else {
            map_lookup(entries, query)
        },
    decreases entries.len(),
{
    reveal_with_fuel(map_lookup, 2);
    let updated = map_put_sorted(entries, field, val);
    if entries.len() == 0 {
        assert(updated.subrange(1, updated.len() as int) =~= Seq::<(Seq<u8>, Value)>::empty());
    } else if entries[0].0 == field {
        let rest = entries.subrange(1, entries.len() as int);
        assert(updated[0] == (field, val));
        assert(updated.subrange(1, updated.len() as int) =~= rest);
    } else if bytes_lt(field, entries[0].0) {
        assert(updated[0] == (field, val));
        assert(updated.subrange(1, updated.len() as int) =~= entries);
    } else {
        let rest = entries.subrange(1, entries.len() as int);
        assert forall|i: int, j: int| 0 <= i < j < rest.len() implies bytes_lt(
            #[trigger] rest[i].0,
            #[trigger] rest[j].0,
        ) by {
            assert(rest[i] == entries[i + 1]);
            assert(rest[j] == entries[j + 1]);
        }
        lemma_map_lookup_put_sorted(rest, field, val, query);
        let tail = map_put_sorted(rest, field, val);
        assert(updated[0] == entries[0]);
        assert(updated.subrange(1, updated.len() as int) =~= tail);
    }
}

/// Lookup after `map_remove_sorted` returns None on `field` and preserves every other key.
pub proof fn lemma_map_lookup_remove_sorted(
    entries: Seq<(Seq<u8>, Value)>,
    field: Seq<u8>,
    query: Seq<u8>,
)
    requires
        forall|i: int, j: int|
            0 <= i < j < entries.len() ==> bytes_lt(#[trigger] entries[i].0, #[trigger] entries[j].0),
    ensures
        map_lookup(map_remove_sorted(entries, field), query) == if query == field {
            None
        } else {
            map_lookup(entries, query)
        },
    decreases entries.len(),
{
    let updated = map_remove_sorted(entries, field);
    if entries.len() == 0 {
    } else if entries[0].0 == field {
        let rest = entries.subrange(1, entries.len() as int);
        assert(updated =~= rest);
        if query == field {
            lemma_map_lookup_absent_when_gt_head(entries, query);
        }
    } else {
        let rest = entries.subrange(1, entries.len() as int);
        assert forall|i: int, j: int| 0 <= i < j < rest.len() implies bytes_lt(
            #[trigger] rest[i].0,
            #[trigger] rest[j].0,
        ) by {
            assert(rest[i] == entries[i + 1]);
            assert(rest[j] == entries[j + 1]);
        }
        lemma_map_lookup_remove_sorted(rest, field, query);
        let tail = map_remove_sorted(rest, field);
        assert(updated[0] == entries[0]);
        assert(updated.subrange(1, updated.len() as int) =~= tail);
    }
}

/// Helper showing that in a strictly sorted map, the head key does not reappear in the tail.
proof fn lemma_map_lookup_absent_when_gt_head(
    entries: Seq<(Seq<u8>, Value)>,
    key: Seq<u8>,
)
    requires
        entries.len() > 0,
        entries[0].0 == key,
        forall|i: int, j: int|
            0 <= i < j < entries.len() ==> bytes_lt(#[trigger] entries[i].0, #[trigger] entries[j].0),
    ensures
        map_lookup(entries.subrange(1, entries.len() as int), key).is_none(),
{
    let rest = entries.subrange(1, entries.len() as int);
    assert forall|k: int| 0 <= k < rest.len() implies (#[trigger] rest[k]).0 != key by {
        assert(rest[k] == entries[k + 1]);
        assert(bytes_lt(entries[0].0, entries[k + 1].0));
        if entries[k + 1].0 == key {
            lemma_bytes_lt_irreflexive(key);
        }
    }
    lemma_map_lookup_none_when_key_missing(rest, key);
}

/// Helper proving `map_lookup` returns None when no entry has key `k`.
proof fn lemma_map_lookup_none_when_key_missing(
    entries: Seq<(Seq<u8>, Value)>,
    k: Seq<u8>,
)
    requires
        forall|i: int| 0 <= i < entries.len() ==> (#[trigger] entries[i]).0 != k,
    ensures
        map_lookup(entries, k).is_none(),
    decreases entries.len(),
{
    if entries.len() > 0 {
        assert(entries[0].0 != k);
        let rest = entries.subrange(1, entries.len() as int);
        assert forall|i: int| 0 <= i < rest.len() implies (#[trigger] rest[i]).0 != k by {
            assert(rest[i] == entries[i + 1]);
        }
        lemma_map_lookup_none_when_key_missing(rest, k);
    }
}

/// `map_put_sorted` preserves strict ascending key order (`map_keys_sorted`).
pub proof fn lemma_map_put_preserves_sorted(
    entries: Seq<(Seq<u8>, Value)>,
    field: Seq<u8>,
    val: Value,
)
    requires
        map_keys_sorted(entries),
    ensures
        map_keys_sorted(map_put_sorted(entries, field, val)),
    decreases entries.len(),
{
    let out = map_put_sorted(entries, field, val);
    if entries.len() == 0 {
    } else if entries[0].0 == field {
        assert forall|i: int, j: int| 0 <= i < j < out.len() implies bytes_lt(
            #[trigger] out[i].0,
            #[trigger] out[j].0,
        ) by {
            if i == 0 {
                assert(out[0].0 == entries[0].0);
                assert(out[j] == entries[j]);
            } else {
                assert(out[i] == entries[i]);
                assert(out[j] == entries[j]);
            }
        }
    } else if bytes_lt(field, entries[0].0) {
        assert forall|i: int, j: int| 0 <= i < j < out.len() implies bytes_lt(
            #[trigger] out[i].0,
            #[trigger] out[j].0,
        ) by {
            if i == 0 {
                assert(out[j] == entries[j - 1]);
                if j > 1 {
                    assert(bytes_lt(entries[0].0, entries[j - 1].0));
                    lemma_bytes_lt_transitive(field, entries[0].0, entries[j - 1].0);
                }
            } else {
                assert(out[i] == entries[i - 1]);
                assert(out[j] == entries[j - 1]);
            }
        }
    } else {
        lemma_bytes_lt_trichotomy(field, entries[0].0);
        assert(bytes_lt(entries[0].0, field));
        let rest = entries.subrange(1, entries.len() as int);
        assert(map_keys_sorted(rest)) by {
            assert forall|i: int, j: int| 0 <= i < j < rest.len() implies bytes_lt(
                #[trigger] rest[i].0,
                #[trigger] rest[j].0,
            ) by {
                assert(rest[i] == entries[i + 1]);
                assert(rest[j] == entries[j + 1]);
            }
        }
        lemma_map_put_preserves_sorted(rest, field, val);
        let tail = map_put_sorted(rest, field, val);
        lemma_map_put_keys_subset(rest, field, val);
        assert forall|i: int, j: int| 0 <= i < j < out.len() implies bytes_lt(
            #[trigger] out[i].0,
            #[trigger] out[j].0,
        ) by {
            if i == 0 {
                assert(out[j] == tail[j - 1]);
                let kj = tail[j - 1].0;
                if kj == field {
                    assert(bytes_lt(entries[0].0, field));
                } else {
                    let m = choose|m: int| #![auto] 0 <= m < rest.len() && rest[m].0 == kj;
                    assert(rest[m] == entries[m + 1]);
                    assert(bytes_lt(entries[0].0, entries[m + 1].0));
                }
            } else {
                assert(out[i] == tail[i - 1]);
                assert(out[j] == tail[j - 1]);
            }
        }
    }
}

/// Every key in `map_put_sorted(entries, field, val)` is either `field` or an existing key in `entries`.
proof fn lemma_map_put_keys_subset(
    entries: Seq<(Seq<u8>, Value)>,
    field: Seq<u8>,
    val: Value,
)
    ensures
        forall|k: int|
            0 <= k < map_put_sorted(entries, field, val).len() ==> (
                (#[trigger] map_put_sorted(entries, field, val)[k]).0 == field
                    || exists|m: int| #![auto] 0 <= m < entries.len() && entries[m].0 == map_put_sorted(entries, field, val)[k].0
            ),
    decreases entries.len(),
{
    let out = map_put_sorted(entries, field, val);
    if entries.len() == 0 {
    } else if entries[0].0 == field {
        assert forall|k: int| 0 <= k < out.len() implies (
            (#[trigger] out[k]).0 == field || exists|m: int| #![auto] 0 <= m < entries.len() && entries[m].0 == out[k].0
        ) by {
            if k > 0 {
                assert(out[k] == entries[k]);
            }
        }
    } else if bytes_lt(field, entries[0].0) {
        assert forall|k: int| 0 <= k < out.len() implies (
            (#[trigger] out[k]).0 == field || exists|m: int| #![auto] 0 <= m < entries.len() && entries[m].0 == out[k].0
        ) by {
            if k > 0 {
                assert(out[k] == entries[k - 1]);
            }
        }
    } else {
        let rest = entries.subrange(1, entries.len() as int);
        lemma_map_put_keys_subset(rest, field, val);
        let tail = map_put_sorted(rest, field, val);
        assert forall|k: int| 0 <= k < out.len() implies (
            (#[trigger] out[k]).0 == field || exists|m: int| #![auto] 0 <= m < entries.len() && entries[m].0 == out[k].0
        ) by {
            if k == 0 {
                assert(out[0] == entries[0]);
            } else {
                assert(out[k] == tail[k - 1]);
                if tail[k - 1].0 != field {
                    let mr = choose|mr: int| #![auto] 0 <= mr < rest.len() && rest[mr].0 == tail[k - 1].0;
                    assert(entries[mr + 1].0 == tail[k - 1].0);
                }
            }
        }
    }
}

/// `map_remove_sorted` preserves strict ascending key order (`map_keys_sorted`).
pub proof fn lemma_map_remove_preserves_sorted(entries: Seq<(Seq<u8>, Value)>, field: Seq<u8>)
    requires
        map_keys_sorted(entries),
    ensures
        map_keys_sorted(map_remove_sorted(entries, field)),
    decreases entries.len(),
{
    let out = map_remove_sorted(entries, field);
    if entries.len() == 0 {
    } else if entries[0].0 == field {
        assert forall|i: int, j: int| 0 <= i < j < out.len() implies bytes_lt(
            #[trigger] out[i].0,
            #[trigger] out[j].0,
        ) by {
            assert(out[i] == entries[i + 1]);
            assert(out[j] == entries[j + 1]);
        }
    } else {
        let rest = entries.subrange(1, entries.len() as int);
        assert(map_keys_sorted(rest)) by {
            assert forall|i: int, j: int| 0 <= i < j < rest.len() implies bytes_lt(
                #[trigger] rest[i].0,
                #[trigger] rest[j].0,
            ) by {
                assert(rest[i] == entries[i + 1]);
                assert(rest[j] == entries[j + 1]);
            }
        }
        lemma_map_remove_preserves_sorted(rest, field);
        lemma_map_remove_keys_subset(rest, field);
        let tail = map_remove_sorted(rest, field);
        assert forall|i: int, j: int| 0 <= i < j < out.len() implies bytes_lt(
            #[trigger] out[i].0,
            #[trigger] out[j].0,
        ) by {
            if i == 0 {
                assert(out[j] == tail[j - 1]);
                let mr = choose|mr: int| #![auto] 0 <= mr < rest.len() && rest[mr].0 == tail[j - 1].0;
                assert(entries[mr + 1].0 == tail[j - 1].0);
                assert(bytes_lt(entries[0].0, entries[mr + 1].0));
            } else {
                assert(out[i] == tail[i - 1]);
                assert(out[j] == tail[j - 1]);
            }
        }
    }
}

/// Every key in `map_remove_sorted(entries, field)` came from `entries`.
proof fn lemma_map_remove_keys_subset(entries: Seq<(Seq<u8>, Value)>, field: Seq<u8>)
    ensures
        forall|k: int|
            0 <= k < map_remove_sorted(entries, field).len() ==> exists|m: int|
                #![auto]
                0 <= m < entries.len() && entries[m].0 == (#[trigger] map_remove_sorted(entries, field)[k]).0,
    decreases entries.len(),
{
    let out = map_remove_sorted(entries, field);
    if entries.len() == 0 {
    } else if entries[0].0 == field {
        assert forall|k: int| 0 <= k < out.len() implies exists|m: int|
            #![auto]
            0 <= m < entries.len() && entries[m].0 == (#[trigger] out[k]).0 by {
            assert(entries[k + 1].0 == out[k].0);
        }
    } else {
        let rest = entries.subrange(1, entries.len() as int);
        lemma_map_remove_keys_subset(rest, field);
        let tail = map_remove_sorted(rest, field);
        assert forall|k: int| 0 <= k < out.len() implies exists|m: int|
            #![auto]
            0 <= m < entries.len() && entries[m].0 == (#[trigger] out[k]).0 by {
            if k == 0 {
                assert(entries[0].0 == out[0].0);
            } else {
                assert(out[k] == tail[k - 1]);
                let mr = choose|mr: int| #![auto] 0 <= mr < rest.len() && rest[mr].0 == tail[k - 1].0;
                assert(entries[mr + 1].0 == out[k].0);
            }
        }
    }
}

// ============================================================================
// 2. MVCC Store State, Visibility and Range Scans
// ============================================================================

/// Empty initial store with watermark zero and no committed events.
pub open spec fn empty_store() -> Store {
    Store { events: Seq::empty(), watermark: 0 }
}

/// Whether committed events carry positive, non-decreasing timestamps and consistent metadata.
pub open spec fn events_wf(events: Seq<StoreEvent>) -> bool {
    (forall|i: int| 0 <= i < events.len() ==> (#[trigger] events[i]).ts > 0)
        && (forall|i: int, j: int|
            0 <= i < j < events.len() ==> (#[trigger] events[i]).ts <= (#[trigger] events[j]).ts)
        && (forall|i: int|
            0 <= i < events.len() ==> match (#[trigger] events[i]).kind {
                StoreEventKind::Put { key: _, record } => {
                    record.mod_ts == events[i].ts && record.create_ts > 0
                        && record.create_ts <= events[i].ts && record.version_count >= 1
                }
                _ => true,
            })
}

/// Well-formedness of a store state.
pub open spec fn store_wf(store: Store) -> bool {
    events_wf(store.events)
}

/// Greatest timestamp present in the store, or zero when empty.
pub open spec fn store_last_ts(store: Store) -> Timestamp {
    if store.events.len() == 0 {
        0
    } else {
        store.events.last().ts
    }
}

/// MVCC visibility of `key` at snapshot `snap` over an event log (`spec/01-mvcc.md`).
pub open spec fn visible_at(
    events: Seq<StoreEvent>,
    key: RawKey,
    snap: Timestamp,
) -> Option<LiveRecord>
    decreases events.len(),
{
    if events.len() == 0 {
        None
    } else {
        let ev = events.last();
        let prev = events.drop_last();
        if ev.ts > snap {
            visible_at(prev, key, snap)
        } else {
            match ev.kind {
                StoreEventKind::Put { key: k, record } => {
                    if k == key {
                        Some(record)
                    } else {
                        visible_at(prev, key, snap)
                    }
                }
                StoreEventKind::Tombstone { key: k } => {
                    if k == key {
                        None
                    } else {
                        visible_at(prev, key, snap)
                    }
                }
                StoreEventKind::RangeTombstone { range } => {
                    if key_in_range(key, range) {
                        None
                    } else {
                        visible_at(prev, key, snap)
                    }
                }
            }
        }
    }
}

/// Visible live record of `key` in `store` at `snap`.
pub open spec fn visible_record(
    store: Store,
    key: RawKey,
    snap: Timestamp,
) -> Option<LiveRecord> {
    visible_at(store.events, key, snap)
}

/// Visible core value of `key` in `store` at `snap`.
pub open spec fn visible_value(store: Store, key: RawKey, snap: Timestamp) -> Option<Value> {
    match visible_record(store, key, snap) {
        Some(rec) => Some(rec.value),
        None => None,
    }
}

/// Watermark-checked point read returning `Err(watermark)` when `snap < store.watermark`.
pub open spec fn read_key_at_snapshot(
    store: Store,
    key: RawKey,
    snap: Timestamp,
) -> Result<Option<LiveRecord>, Timestamp> {
    if snap < store.watermark {
        Err(store.watermark)
    } else {
        Ok(visible_record(store, key, snap))
    }
}

/// Strictly sorted key list invariant.
pub open spec fn keys_strictly_sorted(keys: Seq<RawKey>) -> bool {
    forall|i: int, j: int|
        0 <= i < j < keys.len() ==> bytes_lt(#[trigger] keys[i], #[trigger] keys[j])
}

/// Insert `key` into a sorted deduplicated key sequence.
pub open spec fn insert_sorted_unique_key(keys: Seq<RawKey>, key: RawKey) -> Seq<RawKey>
    decreases keys.len(),
{
    if keys.len() == 0 {
        seq![key]
    } else if keys[0] == key {
        keys
    } else if bytes_lt(key, keys[0]) {
        seq![key] + keys
    } else {
        seq![keys[0]] + insert_sorted_unique_key(keys.subrange(1, keys.len() as int), key)
    }
}

/// Sorted deduplicated set of all keys ever written by a Put in `events`.
pub open spec fn put_keys_in_events(events: Seq<StoreEvent>) -> Seq<RawKey>
    decreases events.len(),
{
    if events.len() == 0 {
        Seq::empty()
    } else {
        let prev_keys = put_keys_in_events(events.drop_last());
        match events.last().kind {
            StoreEventKind::Put { key, .. } => insert_sorted_unique_key(prev_keys, key),
            _ => prev_keys,
        }
    }
}

/// Filter a sorted candidate key list down to live `(key, record)` pairs inside `range` at `snap`.
pub open spec fn collect_live_in_range(
    candidates: Seq<RawKey>,
    events: Seq<StoreEvent>,
    range: KeyRange,
    snap: Timestamp,
) -> Seq<(RawKey, LiveRecord)>
    decreases candidates.len(),
{
    if candidates.len() == 0 {
        Seq::empty()
    } else {
        let k = candidates[0];
        let rest = collect_live_in_range(
            candidates.subrange(1, candidates.len() as int),
            events,
            range,
            snap,
        );
        if key_in_range(k, range) {
            match visible_at(events, k, snap) {
                Some(rec) => seq![(k, rec)] + rest,
                None => rest,
            }
        } else {
            rest
        }
    }
}

/// Constructive range scan over `events` at `snap`, returning live `(key, record)` pairs in key order.
pub open spec fn scan_range_at(
    events: Seq<StoreEvent>,
    range: KeyRange,
    snap: Timestamp,
) -> Seq<(RawKey, LiveRecord)> {
    collect_live_in_range(put_keys_in_events(events), events, range, snap)
}

/// Range scan over `store` at `snap` in ascending bytewise key order.
pub open spec fn scan_range(
    store: Store,
    range: KeyRange,
    snap: Timestamp,
) -> Seq<(RawKey, LiveRecord)> {
    scan_range_at(store.events, range, snap)
}

/// Apply an optional page limit to a range-scan result, reporting whether more entries existed.
pub open spec fn apply_scan_limit(
    entries: Seq<(RawKey, LiveRecord)>,
    limit: Option<nat>,
) -> (Seq<(RawKey, LiveRecord)>, bool) {
    match limit {
        None => (entries, false),
        Some(lim) => {
            if entries.len() <= lim {
                (entries, false)
            } else {
                (entries.subrange(0, lim as int), true)
            }
        }
    }
}

/// `insert_sorted_unique_key` preserves strict sorting and adds `key` while keeping all existing keys.
pub proof fn lemma_insert_sorted_unique_key_spec(
    keys: Seq<RawKey>,
    key: RawKey,
    probe: RawKey,
)
    requires
        keys_strictly_sorted(keys),
    ensures
        keys_strictly_sorted(insert_sorted_unique_key(keys, key)),
        insert_sorted_unique_key(keys, key).contains(probe) <==> (probe == key || keys.contains(probe)),
    decreases keys.len(),
{
    let out = insert_sorted_unique_key(keys, key);
    if keys.len() == 0 {
        if out.contains(probe) {
            let idx = choose|idx: int| 0 <= idx < out.len() && out[idx] == probe;
            assert(idx == 0);
        }
        if probe == key {
            assert(out[0] == probe);
        }
    } else if keys[0] == key {
        assert(out == keys);
        if probe == key {
            assert(keys[0] == probe);
        }
    } else if bytes_lt(key, keys[0]) {
        assert forall|i: int, j: int| 0 <= i < j < out.len() implies bytes_lt(
            #[trigger] out[i],
            #[trigger] out[j],
        ) by {
            if i == 0 {
                assert(out[j] == keys[j - 1]);
                if j > 1 {
                    assert(bytes_lt(keys[0], keys[j - 1]));
                    lemma_bytes_lt_transitive(key, keys[0], keys[j - 1]);
                }
            } else {
                assert(out[i] == keys[i - 1]);
                assert(out[j] == keys[j - 1]);
            }
        }
        if out.contains(probe) {
            let idx = choose|idx: int| 0 <= idx < out.len() && out[idx] == probe;
            if idx == 0 {
                assert(probe == key);
            } else {
                assert(keys[idx - 1] == probe);
            }
        }
        if probe == key {
            assert(out[0] == probe);
        } else if keys.contains(probe) {
            let idx = choose|idx: int| 0 <= idx < keys.len() && keys[idx] == probe;
            assert(out[idx + 1] == probe);
        }
    } else {
        lemma_bytes_lt_trichotomy(key, keys[0]);
        assert(bytes_lt(keys[0], key));
        let rest = keys.subrange(1, keys.len() as int);
        assert(keys_strictly_sorted(rest)) by {
            assert forall|i: int, j: int| 0 <= i < j < rest.len() implies bytes_lt(
                #[trigger] rest[i],
                #[trigger] rest[j],
            ) by {
                assert(rest[i] == keys[i + 1]);
                assert(rest[j] == keys[j + 1]);
            }
        }
        lemma_insert_sorted_unique_key_spec(rest, key, probe);
        let tail = insert_sorted_unique_key(rest, key);
        assert forall|i: int, j: int| 0 <= i < j < out.len() implies bytes_lt(
            #[trigger] out[i],
            #[trigger] out[j],
        ) by {
            if i == 0 {
                assert(out[j] == tail[j - 1]);
                let kj = tail[j - 1];
                assert(tail.contains(kj));
                lemma_insert_sorted_unique_key_spec(rest, key, kj);
                if kj == key {
                    assert(bytes_lt(keys[0], key));
                } else {
                    let mr = choose|mr: int| 0 <= mr < rest.len() && rest[mr] == kj;
                    assert(keys[mr + 1] == kj);
                    assert(bytes_lt(keys[0], keys[mr + 1]));
                }
            } else {
                assert(out[i] == tail[i - 1]);
                assert(out[j] == tail[j - 1]);
            }
        }
        if out.contains(probe) {
            let idx = choose|idx: int| 0 <= idx < out.len() && out[idx] == probe;
            if idx == 0 {
                assert(keys[0] == probe);
            } else {
                assert(tail[idx - 1] == probe);
                assert(tail.contains(probe));
                if probe != key {
                    let mr = choose|mr: int| 0 <= mr < rest.len() && rest[mr] == probe;
                    assert(keys[mr + 1] == probe);
                }
            }
        }
        if probe == key {
            assert(tail.contains(probe));
            let idx = choose|idx: int| 0 <= idx < tail.len() && tail[idx] == probe;
            assert(out[idx + 1] == probe);
        } else if keys.contains(probe) {
            let idx = choose|idx: int| 0 <= idx < keys.len() && keys[idx] == probe;
            if idx == 0 {
                assert(out[0] == probe);
            } else {
                assert(rest[idx - 1] == probe);
                assert(rest.contains(probe));
                assert(tail.contains(probe));
                let tidx = choose|tidx: int| 0 <= tidx < tail.len() && tail[tidx] == probe;
                assert(out[tidx + 1] == probe);
            }
        }
    }
}

/// `put_keys_in_events` is strictly sorted and contains every key visible at any snapshot.
pub proof fn lemma_put_keys_complete_and_sorted(
    events: Seq<StoreEvent>,
    key: RawKey,
    snap: Timestamp,
)
    ensures
        keys_strictly_sorted(put_keys_in_events(events)),
        visible_at(events, key, snap).is_some() ==> put_keys_in_events(events).contains(key),
    decreases events.len(),
{
    if events.len() > 0 {
        let prev = events.drop_last();
        lemma_put_keys_complete_and_sorted(prev, key, snap);
        let prev_keys = put_keys_in_events(prev);
        match events.last().kind {
            StoreEventKind::Put { key: pk, .. } => {
                lemma_insert_sorted_unique_key_spec(prev_keys, pk, key);
            }
            _ => {}
        }
    }
}

/// Lookup a key inside a sorted `(RawKey, LiveRecord)` scan output sequence.
pub open spec fn scan_entries_lookup(
    entries: Seq<(RawKey, LiveRecord)>,
    key: RawKey,
) -> Option<LiveRecord>
    decreases entries.len(),
{
    if entries.len() == 0 {
        None
    } else if entries[0].0 == key {
        Some(entries[0].1)
    } else {
        scan_entries_lookup(entries.subrange(1, entries.len() as int), key)
    }
}

/// Whether a sequence of `(RawKey, LiveRecord)` pairs has strictly ascending keys.
pub open spec fn scan_entries_sorted(entries: Seq<(RawKey, LiveRecord)>) -> bool {
    forall|i: int, j: int|
        0 <= i < j < entries.len() ==> bytes_lt(#[trigger] entries[i].0, #[trigger] entries[j].0)
}

/// Helper characterizing `collect_live_in_range` on any strictly sorted candidate list.
proof fn lemma_collect_live_in_range_characterization(
    candidates: Seq<RawKey>,
    events: Seq<StoreEvent>,
    range: KeyRange,
    snap: Timestamp,
    probe: RawKey,
)
    requires
        keys_strictly_sorted(candidates),
    ensures
        scan_entries_sorted(collect_live_in_range(candidates, events, range, snap)),
        scan_entries_lookup(collect_live_in_range(candidates, events, range, snap), probe)
            == if candidates.contains(probe) && key_in_range(probe, range) {
                visible_at(events, probe, snap)
            } else {
                None
            },
    decreases candidates.len(),
{
    let out = collect_live_in_range(candidates, events, range, snap);
    if candidates.len() == 0 {
    } else {
        let head = candidates[0];
        let rest = candidates.subrange(1, candidates.len() as int);
        assert(keys_strictly_sorted(rest)) by {
            assert forall|i: int, j: int| 0 <= i < j < rest.len() implies bytes_lt(
                #[trigger] rest[i],
                #[trigger] rest[j],
            ) by {
                assert(rest[i] == candidates[i + 1]);
                assert(rest[j] == candidates[j + 1]);
            }
        }
        lemma_collect_live_in_range_characterization(rest, events, range, snap, probe);
        let tail = collect_live_in_range(rest, events, range, snap);

        assert(candidates.contains(probe) <==> (probe == head || rest.contains(probe))) by {
            if candidates.contains(probe) {
                let idx = choose|idx: int| 0 <= idx < candidates.len() && candidates[idx] == probe;
                if idx > 0 {
                    assert(rest[idx - 1] == probe);
                }
            }
            if probe == head {
                assert(candidates[0] == probe);
            } else if rest.contains(probe) {
                let idx = choose|idx: int| 0 <= idx < rest.len() && rest[idx] == probe;
                assert(candidates[idx + 1] == probe);
            }
        }
        if probe == head && rest.contains(probe) {
            let idx = choose|idx: int| 0 <= idx < rest.len() && rest[idx] == probe;
            assert(candidates[idx + 1] == head);
            assert(bytes_lt(candidates[0], candidates[idx + 1]));
            lemma_bytes_lt_irreflexive(head);
        }

        if key_in_range(head, range) {
            if let Some(rec) = visible_at(events, head, snap) {
                assert(out[0] == (head, rec));
                assert(out.subrange(1, out.len() as int) =~= tail);
                assert forall|i: int, j: int| 0 <= i < j < out.len() implies bytes_lt(
                    #[trigger] out[i].0,
                    #[trigger] out[j].0,
                ) by {
                    if i == 0 {
                        assert(out[j] == tail[j - 1]);
                        let kj = tail[j - 1].0;
                        lemma_collect_entry_in_candidates(rest, events, range, snap, j - 1);
                        let mr = choose|mr: int| 0 <= mr < rest.len() && rest[mr] == kj;
                        assert(candidates[mr + 1] == kj);
                        assert(bytes_lt(candidates[0], candidates[mr + 1]));
                    } else {
                        assert(out[i] == tail[i - 1]);
                        assert(out[j] == tail[j - 1]);
                    }
                }
            }
        }
    }
}

/// Every entry emitted by `collect_live_in_range` comes from `candidates`.
proof fn lemma_collect_entry_in_candidates(
    candidates: Seq<RawKey>,
    events: Seq<StoreEvent>,
    range: KeyRange,
    snap: Timestamp,
    idx: int,
)
    requires
        0 <= idx < collect_live_in_range(candidates, events, range, snap).len(),
    ensures
        candidates.contains(collect_live_in_range(candidates, events, range, snap)[idx].0),
    decreases candidates.len(),
{
    let out = collect_live_in_range(candidates, events, range, snap);
    let head = candidates[0];
    let rest = candidates.subrange(1, candidates.len() as int);
    if key_in_range(head, range) && visible_at(events, head, snap).is_some() {
        if idx == 0 {
            assert(candidates[0] == out[0].0);
        } else {
            let tail = collect_live_in_range(rest, events, range, snap);
            assert(out[idx] == tail[idx - 1]);
            lemma_collect_entry_in_candidates(rest, events, range, snap, idx - 1);
            let mr = choose|mr: int| 0 <= mr < rest.len() && rest[mr] == tail[idx - 1].0;
            assert(candidates[mr + 1] == out[idx].0);
        }
    } else {
        lemma_collect_entry_in_candidates(rest, events, range, snap, idx);
        let mr = choose|mr: int| 0 <= mr < rest.len() && rest[mr] == out[idx].0;
        assert(candidates[mr + 1] == out[idx].0);
    }
}

/// Range scan returns strictly sorted keys and matches `visible_at` on every key in `range`.
pub proof fn lemma_scan_range_sound_and_complete(
    events: Seq<StoreEvent>,
    range: KeyRange,
    snap: Timestamp,
    key: RawKey,
)
    ensures
        scan_entries_sorted(scan_range_at(events, range, snap)),
        scan_entries_lookup(scan_range_at(events, range, snap), key) == if key_in_range(key, range) {
            visible_at(events, key, snap)
        } else {
            None
        },
{
    lemma_put_keys_complete_and_sorted(events, key, snap);
    lemma_collect_live_in_range_characterization(
        put_keys_in_events(events),
        events,
        range,
        snap,
        key,
    );
}

/// Two strictly sorted `(RawKey, LiveRecord)` sequences that agree on `scan_entries_lookup` for all keys are equal.
pub proof fn lemma_sorted_scan_entries_extensional(
    a: Seq<(RawKey, LiveRecord)>,
    b: Seq<(RawKey, LiveRecord)>,
)
    requires
        scan_entries_sorted(a),
        scan_entries_sorted(b),
        forall|k: RawKey| #[trigger] scan_entries_lookup(a, k) == scan_entries_lookup(b, k),
    ensures
        a == b,
    decreases a.len() + b.len(),
{
    reveal_with_fuel(scan_entries_lookup, 2);
    if a.len() == 0 && b.len() == 0 {
        assert(a =~= b);
    } else if a.len() == 0 {
        let k0 = b[0].0;
        assert(scan_entries_lookup(b, k0) == Some(b[0].1));
        assert(scan_entries_lookup(a, k0).is_none());
    } else if b.len() == 0 {
        let k0 = a[0].0;
        assert(scan_entries_lookup(a, k0) == Some(a[0].1));
        assert(scan_entries_lookup(b, k0).is_none());
    } else {
        let ka = a[0].0;
        let kb = b[0].0;
        lemma_bytes_lt_trichotomy(ka, kb);
        if bytes_lt(ka, kb) {
            assert(scan_entries_lookup(a, ka) == Some(a[0].1));
            assert(scan_entries_lookup(b, ka) == Some(a[0].1));
            lemma_scan_lookup_some_implies_member(b, ka);
            let j = choose|j: int| #![auto] 0 <= j < b.len() && b[j].0 == ka;
            if j == 0 {
                lemma_bytes_lt_irreflexive(ka);
            } else {
                assert(bytes_lt(b[0].0, b[j].0));
                lemma_bytes_lt_asymmetric(ka, kb);
            }
        } else if bytes_lt(kb, ka) {
            assert(scan_entries_lookup(b, kb) == Some(b[0].1));
            assert(scan_entries_lookup(a, kb) == Some(b[0].1));
            lemma_scan_lookup_some_implies_member(a, kb);
            let i = choose|i: int| #![auto] 0 <= i < a.len() && a[i].0 == kb;
            if i == 0 {
                lemma_bytes_lt_irreflexive(kb);
            } else {
                assert(bytes_lt(a[0].0, a[i].0));
                lemma_bytes_lt_asymmetric(kb, ka);
            }
        } else {
            assert(ka == kb);
            assert(scan_entries_lookup(a, ka) == Some(a[0].1));
            assert(scan_entries_lookup(b, ka) == Some(b[0].1));
            assert(a[0] == b[0]);
            let ra = a.subrange(1, a.len() as int);
            let rb = b.subrange(1, b.len() as int);
            assert(scan_entries_sorted(ra)) by {
                assert forall|i: int, j: int| 0 <= i < j < ra.len() implies bytes_lt(
                    #[trigger] ra[i].0,
                    #[trigger] ra[j].0,
                ) by {
                    assert(ra[i] == a[i + 1]);
                    assert(ra[j] == a[j + 1]);
                }
            }
            assert(scan_entries_sorted(rb)) by {
                assert forall|i: int, j: int| 0 <= i < j < rb.len() implies bytes_lt(
                    #[trigger] rb[i].0,
                    #[trigger] rb[j].0,
                ) by {
                    assert(rb[i] == b[i + 1]);
                    assert(rb[j] == b[j + 1]);
                }
            }
            assert forall|k: RawKey| #[trigger] scan_entries_lookup(ra, k) == scan_entries_lookup(rb, k) by {
                if k == ka {
                    lemma_scan_lookup_absent_in_sorted_tail(a, ka);
                    lemma_scan_lookup_absent_in_sorted_tail(b, ka);
                } else {
                    assert(scan_entries_lookup(a, k) == scan_entries_lookup(ra, k));
                    assert(scan_entries_lookup(b, k) == scan_entries_lookup(rb, k));
                }
            }
            lemma_sorted_scan_entries_extensional(ra, rb);
            assert(a =~= seq![a[0]] + ra);
            assert(b =~= seq![b[0]] + rb);
        }
    }
}

/// Helper showing that `scan_entries_lookup` returning `Some` witnesses an index in `entries`.
pub proof fn lemma_scan_lookup_some_implies_member(
    entries: Seq<(RawKey, LiveRecord)>,
    key: RawKey,
)
    requires
        scan_entries_lookup(entries, key).is_some(),
    ensures
        exists|i: int| 0 <= i < entries.len() && (#[trigger] entries[i]).0 == key,
    decreases entries.len(),
{
    if entries[0].0 == key {
    } else {
        let rest = entries.subrange(1, entries.len() as int);
        lemma_scan_lookup_some_implies_member(rest, key);
        let i = choose|i: int| 0 <= i < rest.len() && (#[trigger] rest[i]).0 == key;
        assert(entries[i + 1].0 == key);
    }
}

/// Helper showing the head key of a strictly sorted scan sequence is absent from its tail.
proof fn lemma_scan_lookup_absent_in_sorted_tail(
    entries: Seq<(RawKey, LiveRecord)>,
    key: RawKey,
)
    requires
        entries.len() > 0,
        entries[0].0 == key,
        scan_entries_sorted(entries),
    ensures
        scan_entries_lookup(entries.subrange(1, entries.len() as int), key).is_none(),
{
    let rest = entries.subrange(1, entries.len() as int);
    assert forall|i: int| 0 <= i < rest.len() implies (#[trigger] rest[i]).0 != key by {
        assert(rest[i] == entries[i + 1]);
        assert(bytes_lt(entries[0].0, entries[i + 1].0));
        if entries[i + 1].0 == key {
            lemma_bytes_lt_irreflexive(key);
        }
    }
    lemma_scan_lookup_none_when_missing(rest, key);
}

/// Helper proving `scan_entries_lookup` returns `None` when no entry matches `key`.
pub proof fn lemma_scan_lookup_none_when_missing(
    entries: Seq<(RawKey, LiveRecord)>,
    key: RawKey,
)
    requires
        forall|i: int| 0 <= i < entries.len() ==> (#[trigger] entries[i]).0 != key,
    ensures
        scan_entries_lookup(entries, key).is_none(),
    decreases entries.len(),
{
    if entries.len() > 0 {
        let rest = entries.subrange(1, entries.len() as int);
        assert forall|i: int| 0 <= i < rest.len() implies (#[trigger] rest[i]).0 != key by {
            assert(rest[i] == entries[i + 1]);
        }
        lemma_scan_lookup_none_when_missing(rest, key);
    }
}

/// Strictly sorted `(RawKey, LiveRecord)` entries map every valid index `idx` to `Some(entries[idx].1)`.
pub proof fn lemma_sorted_scan_entries_lookup_index(
    entries: Seq<(RawKey, LiveRecord)>,
    idx: int,
)
    requires
        scan_entries_sorted(entries),
        0 <= idx < entries.len(),
    ensures
        scan_entries_lookup(entries, entries[idx].0) == Some(entries[idx].1),
    decreases entries.len(),
{
    if idx > 0 {
        assert(bytes_lt(entries[0].0, entries[idx].0));
        if entries[0].0 == entries[idx].0 {
            lemma_bytes_lt_irreflexive(entries[0].0);
        }
        let rest = entries.subrange(1, entries.len() as int);
        assert(scan_entries_sorted(rest)) by {
            assert forall|i: int, j: int| 0 <= i < j < rest.len() implies bytes_lt(
                #[trigger] rest[i].0,
                #[trigger] rest[j].0,
            ) by {
                assert(rest[i] == entries[i + 1] && rest[j] == entries[j + 1]);
            }
        }
        assert(rest[idx - 1] == entries[idx]);
        lemma_sorted_scan_entries_lookup_index(rest, idx - 1);
    }
}

// ============================================================================
// 3. Compares and Unchanged-Since Semantics (Specifications 07 and 08)
// ============================================================================

/// Compare two natural numbers (timestamps or version counts) with a relational operator.
pub open spec fn compare_nat(stored: nat, op: CompareOp, target: nat) -> bool {
    match op {
        CompareOp::Equal => stored == target,
        CompareOp::NotEqual => stored != target,
        CompareOp::Less => stored < target,
        CompareOp::LessEqual => stored <= target,
        CompareOp::Greater => stored > target,
        CompareOp::GreaterEqual => stored >= target,
    }
}

/// Evaluate a compare target against an optional live record (absent has metadata 0 and fails value compares).
pub open spec fn eval_compare_target(
    found: Option<LiveRecord>,
    target: CompareTarget,
) -> CompareOutcome {
    match (target, found) {
        (CompareTarget::Value { .. }, None) | (CompareTarget::Field { .. }, None) => {
            CompareOutcome::False
        }
        (CompareTarget::Value { op, expected }, Some(rec)) => {
            compare_values(rec.value, op, expected)
        }
        (CompareTarget::Field { path, op, expected }, Some(rec)) => {
            compare_at_path(rec.value, path, op, expected)
        }
        (CompareTarget::CreateVersion { op, expected_ts }, opt) => {
            let actual = match opt {
                Some(rec) => rec.create_ts,
                None => 0nat,
            };
            if compare_nat(actual, op, expected_ts) {
                CompareOutcome::True
            } else {
                CompareOutcome::False
            }
        }
        (CompareTarget::ModVersion { op, expected_ts }, opt) => {
            let actual = match opt {
                Some(rec) => rec.mod_ts,
                None => 0nat,
            };
            if compare_nat(actual, op, expected_ts) {
                CompareOutcome::True
            } else {
                CompareOutcome::False
            }
        }
        (CompareTarget::VersionCount { op, expected_count }, opt) => {
            let actual = match opt {
                Some(rec) => rec.version_count,
                None => 0nat,
            };
            if compare_nat(actual, op, expected_count) {
                CompareOutcome::True
            } else {
                CompareOutcome::False
            }
        }
    }
}

/// Evaluate a range compare across the sorted live entries of a range (`spec/08` holds when empty).
pub open spec fn eval_range_compare_entries(
    entries: Seq<(RawKey, LiveRecord)>,
    target: CompareTarget,
) -> CompareOutcome
    decreases entries.len(),
{
    if entries.len() == 0 {
        CompareOutcome::True
    } else {
        let head = eval_compare_target(Some(entries[0].1), target);
        let tail = eval_range_compare_entries(entries.subrange(1, entries.len() as int), target);
        match head {
            CompareOutcome::Refused { left, right } => CompareOutcome::Refused { left, right },
            CompareOutcome::False => match tail {
                CompareOutcome::Refused { left, right } => CompareOutcome::Refused { left, right },
                _ => CompareOutcome::False,
            },
            CompareOutcome::True => tail,
        }
    }
}

/// Whether any entry in `entries` has a key lying in `range`.
pub open spec fn any_entry_in_range(
    entries: Seq<(RawKey, LiveRecord)>,
    range: KeyRange,
) -> bool
    decreases entries.len(),
{
    if entries.len() == 0 {
        false
    } else {
        key_in_range(entries[0].0, range)
            || any_entry_in_range(entries.subrange(1, entries.len() as int), range)
    }
}

/// Whether a single event `ev` applied after `prefix` changed at least one key in `range` (`spec/08` line 68).
pub open spec fn event_changes_range(
    prefix: Seq<StoreEvent>,
    ev: StoreEvent,
    range: KeyRange,
) -> bool {
    match ev.kind {
        StoreEventKind::Put { key, .. } => key_in_range(key, range),
        StoreEventKind::Tombstone { key } => {
            key_in_range(key, range) && visible_at(prefix, key, ev.ts).is_some()
        }
        StoreEventKind::RangeTombstone { range: del_range } => {
            any_entry_in_range(scan_range_at(prefix, del_range, ev.ts), range)
        }
    }
}

/// Whether no event in `events` with timestamp in `(snapshot, commit_ts]` changed `range`.
pub open spec fn events_unchanged_since(
    events: Seq<StoreEvent>,
    range: KeyRange,
    snapshot: Timestamp,
    commit_ts: Timestamp,
) -> bool
    decreases events.len(),
{
    if events.len() == 0 {
        true
    } else {
        let prev = events.drop_last();
        let ev = events.last();
        events_unchanged_since(prev, range, snapshot, commit_ts)
            && !(snapshot < ev.ts && ev.ts <= commit_ts && event_changes_range(prev, ev, range))
    }
}

/// Evaluate a single `Compare` against `store` at `commit_ts`.
pub open spec fn eval_single_compare(
    cmp: Compare,
    store: Store,
    commit_ts: Timestamp,
) -> ComparesEval {
    match cmp {
        Compare::Point { key, target } => {
            match eval_compare_target(visible_record(store, key, commit_ts), target) {
                CompareOutcome::True => ComparesEval::AllTrue,
                CompareOutcome::False => ComparesEval::SomeFalse,
                CompareOutcome::Refused { left, right } => {
                    ComparesEval::Refused(TxnRefusal::UnorderedCompare { left, right })
                }
            }
        }
        Compare::Range { range, target } => {
            match eval_range_compare_entries(scan_range(store, range, commit_ts), target) {
                CompareOutcome::True => ComparesEval::AllTrue,
                CompareOutcome::False => ComparesEval::SomeFalse,
                CompareOutcome::Refused { left, right } => {
                    ComparesEval::Refused(TxnRefusal::UnorderedCompare { left, right })
                }
            }
        }
        Compare::UnchangedSince { range, snapshot } => {
            if snapshot < store.watermark {
                ComparesEval::Refused(TxnRefusal::Compacted {
                    snapshot,
                    watermark: store.watermark,
                })
            } else if events_unchanged_since(store.events, range, snapshot, commit_ts) {
                ComparesEval::AllTrue
            } else {
                ComparesEval::SomeFalse
            }
        }
    }
}

/// Evaluate every compare in `compares`, propagating any refusal even after an earlier False.
pub open spec fn eval_compares(
    compares: Seq<Compare>,
    store: Store,
    commit_ts: Timestamp,
) -> ComparesEval
    decreases compares.len(),
{
    if compares.len() == 0 {
        ComparesEval::AllTrue
    } else {
        let head = eval_single_compare(compares[0], store, commit_ts);
        let tail = eval_compares(compares.subrange(1, compares.len() as int), store, commit_ts);
        match head {
            ComparesEval::Refused(r) => ComparesEval::Refused(r),
            ComparesEval::SomeFalse => match tail {
                ComparesEval::Refused(r) => ComparesEval::Refused(r),
                _ => ComparesEval::SomeFalse,
            },
            ComparesEval::AllTrue => tail,
        }
    }
}

/// `any_entry_in_range` holds if and only if some entry in `entries` has its key in `range`.
pub proof fn lemma_any_entry_in_range_iff(
    entries: Seq<(RawKey, LiveRecord)>,
    range: KeyRange,
)
    ensures
        any_entry_in_range(entries, range) <==> exists|i: int|
            0 <= i < entries.len() && key_in_range((#[trigger] entries[i]).0, range),
    decreases entries.len(),
{
    if entries.len() > 0 {
        let rest = entries.subrange(1, entries.len() as int);
        lemma_any_entry_in_range_iff(rest, range);
        if any_entry_in_range(entries, range) {
            if key_in_range(entries[0].0, range) {
                assert(key_in_range(entries[0].0, range));
            } else {
                let i = choose|i: int| 0 <= i < rest.len() && key_in_range((#[trigger] rest[i]).0, range);
                assert(entries[i + 1] == rest[i]);
            }
        } else {
            assert forall|i: int| 0 <= i < entries.len() implies !key_in_range(
                (#[trigger] entries[i]).0,
                range,
            ) by {
                if i > 0 {
                    assert(rest[i - 1] == entries[i]);
                }
            }
        }
    }
}

/// Helper: `eval_range_compare_entries` with metadata targets never returns `Refused`.
proof fn lemma_range_metadata_compare_never_refused(
    entries: Seq<(RawKey, LiveRecord)>,
    target: CompareTarget,
)
    requires
        match target {
            CompareTarget::CreateVersion { .. }
            | CompareTarget::ModVersion { .. }
            | CompareTarget::VersionCount { .. } => true,
            _ => false,
        },
    ensures
        !(eval_range_compare_entries(entries, target) matches CompareOutcome::Refused { .. }),
    decreases entries.len(),
{
    if entries.len() > 0 {
        lemma_range_metadata_compare_never_refused(
            entries.subrange(1, entries.len() as int),
            target,
        );
    }
}

/// Metadata compares (`CreateVersion`, `ModVersion`, `VersionCount`) and above-watermark `UnchangedSince` compares never refuse.
pub proof fn lemma_metadata_compare_never_refuses(
    cmp: Compare,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        match cmp {
            Compare::Point { target, .. } | Compare::Range { target, .. } => match target {
                CompareTarget::CreateVersion { .. }
                | CompareTarget::ModVersion { .. }
                | CompareTarget::VersionCount { .. } => true,
                _ => false,
            },
            Compare::UnchangedSince { snapshot, .. } => snapshot >= store.watermark,
        },
    ensures
        !(eval_single_compare(cmp, store, commit_ts) matches ComparesEval::Refused(_)),
{
    if let Compare::Range { range, target } = cmp {
        lemma_range_metadata_compare_never_refused(scan_range(store, range, commit_ts), target);
    }
}

/// A range compare `CreateVersion == 0` on a well-formed store never refuses and holds iff the range has no live keys.
pub proof fn lemma_range_create_zero_iff_empty(
    store: Store,
    range: KeyRange,
    ts: Timestamp,
)
    requires
        store_wf(store),
    ensures
        eval_single_compare(
            Compare::Range {
                range,
                target: CompareTarget::CreateVersion { op: CompareOp::Equal, expected_ts: 0 },
            },
            store,
            ts,
        ) == if scan_range(store, range, ts).len() == 0 {
            ComparesEval::AllTrue
        } else {
            ComparesEval::SomeFalse
        },
{
    let scanned = scan_range(store, range, ts);
    if scanned.len() > 0 {
        let k0 = scanned[0].0;
        lemma_scan_range_sound_and_complete(store.events, range, ts, k0);
        assert(scan_entries_lookup(scanned, k0) == Some(scanned[0].1));
        assert(visible_record(store, k0, ts) == Some(scanned[0].1));
        lemma_visible_record_wf(store.events, k0, ts);
        assert(scanned[0].1.create_ts > 0);
        lemma_range_metadata_compare_never_refused(
            scanned.subrange(1, scanned.len() as int),
            CompareTarget::CreateVersion { op: CompareOp::Equal, expected_ts: 0 },
        );
    }
}

/// Evaluating `eval_compares` distributes over compare-sequence concatenation for both `AllTrue` and non-refusal.
pub proof fn lemma_eval_compares_concat(
    a: Seq<Compare>,
    b: Seq<Compare>,
    store: Store,
    commit_ts: Timestamp,
)
    ensures
        (eval_compares(a + b, store, commit_ts) == ComparesEval::AllTrue) <==> (
            eval_compares(a, store, commit_ts) == ComparesEval::AllTrue
                && eval_compares(b, store, commit_ts) == ComparesEval::AllTrue
        ),
        (!(eval_compares(a, store, commit_ts) matches ComparesEval::Refused(_))
            && !(eval_compares(b, store, commit_ts) matches ComparesEval::Refused(_)))
            <==> !(eval_compares(a + b, store, commit_ts) matches ComparesEval::Refused(_)),
    decreases a.len(),
{
    if a.len() == 0 {
        assert(a + b =~= b);
    } else {
        let a_tail = a.subrange(1, a.len() as int);
        assert((a + b)[0] == a[0]);
        assert((a + b).subrange(1, (a + b).len() as int) =~= a_tail + b);
        lemma_eval_compares_concat(a_tail, b, store, commit_ts);
    }
}

/// Pointwise characterization of `eval_compares` without fuel or subrange unfolding.
pub proof fn lemma_eval_compares_all_true_iff(
    cmps: Seq<Compare>,
    store: Store,
    commit_ts: Timestamp,
)
    ensures
        (forall|i: int|
            0 <= i < cmps.len()
                ==> !(eval_single_compare(#[trigger] cmps[i], store, commit_ts)
                    matches ComparesEval::Refused(_)))
            <==> !(eval_compares(cmps, store, commit_ts) matches ComparesEval::Refused(_)),
        (eval_compares(cmps, store, commit_ts) == ComparesEval::AllTrue) <==> (forall|i: int|
            0 <= i < cmps.len()
                ==> eval_single_compare(#[trigger] cmps[i], store, commit_ts)
                    == ComparesEval::AllTrue),
    decreases cmps.len(),
{
    if cmps.len() > 0 {
        let rest = cmps.subrange(1, cmps.len() as int);
        lemma_eval_compares_all_true_iff(rest, store, commit_ts);
        if forall|i: int|
            0 <= i < cmps.len()
                ==> !(eval_single_compare(#[trigger] cmps[i], store, commit_ts)
                    matches ComparesEval::Refused(_))
        {
            assert(!(eval_single_compare(cmps[0], store, commit_ts) matches ComparesEval::Refused(_)));
            assert forall|i: int| 0 <= i < rest.len() implies !(eval_single_compare(
                #[trigger] rest[i],
                store,
                commit_ts,
            ) matches ComparesEval::Refused(_)) by {
                assert(rest[i] == cmps[i + 1]);
            }
        }
        if !(eval_compares(cmps, store, commit_ts) matches ComparesEval::Refused(_)) {
            assert forall|i: int| 0 <= i < cmps.len() implies !(eval_single_compare(
                #[trigger] cmps[i],
                store,
                commit_ts,
            ) matches ComparesEval::Refused(_)) by {
                if i > 0 {
                    assert(cmps[i] == rest[i - 1]);
                }
            }
        }
        if eval_compares(cmps, store, commit_ts) == ComparesEval::AllTrue {
            assert forall|i: int| 0 <= i < cmps.len() implies eval_single_compare(
                #[trigger] cmps[i],
                store,
                commit_ts,
            ) == ComparesEval::AllTrue by {
                if i > 0 {
                    assert(cmps[i] == rest[i - 1]);
                }
            }
        }
        if forall|i: int|
            0 <= i < cmps.len()
                ==> eval_single_compare(#[trigger] cmps[i], store, commit_ts)
                    == ComparesEval::AllTrue
        {
            assert(eval_single_compare(cmps[0], store, commit_ts) == ComparesEval::AllTrue);
            assert forall|i: int| 0 <= i < rest.len() implies eval_single_compare(
                #[trigger] rest[i],
                store,
                commit_ts,
            ) == ComparesEval::AllTrue by {
                assert(rest[i] == cmps[i + 1]);
            }
        }
    }
}

// ============================================================================
// 4. Atomic Mutations and Branch Application
// ============================================================================

/// Little-endian unsigned integer value of `bytes` padded or truncated to `width` bytes.
pub open spec fn le_bytes_to_nat(bytes: Seq<u8>, width: nat) -> nat
    decreases width,
{
    if width == 0 {
        0nat
    } else {
        let idx = (width - 1) as int;
        let high_byte: nat = if idx < bytes.len() { bytes[idx] as nat } else { 0nat };
        le_bytes_to_nat(bytes, (width - 1) as nat) + high_byte * (crate::value::pow2((8 * (width - 1)) as nat) as nat)
    }
}

/// Encode `val` modulo `2^(8 * width)` as `width` little-endian bytes.
pub open spec fn nat_to_le_bytes(val: nat, width: nat) -> Seq<u8>
    decreases width,
{
    if width == 0 {
        Seq::empty()
    } else {
        seq![(val % 256nat) as u8] + nat_to_le_bytes(val / 256nat, (width - 1) as nat)
    }
}

/// Apply a `ByteMutation` to an optional current byte string (`spec/01-mvcc.md` Blind Deltas).
pub open spec fn apply_byte_mutation(
    mutation: ByteMutation,
    current: Option<Seq<u8>>,
    param: Seq<u8>,
) -> Seq<u8> {
    match mutation {
        ByteMutation::AddWrapping { width } => {
            let base = match current {
                Some(b) => le_bytes_to_nat(b, width),
                None => 0nat,
            };
            let delta = le_bytes_to_nat(param, width);
            let modulus = crate::value::pow2((8 * width) as nat) as nat;
            if modulus == 0 {
                Seq::empty()
            } else {
                nat_to_le_bytes((base + delta) % modulus, width)
            }
        }
        ByteMutation::MaxUnsigned { width } => match current {
            None => nat_to_le_bytes(le_bytes_to_nat(param, width), width),
            Some(b) => {
                let bv = le_bytes_to_nat(b, width);
                let pv = le_bytes_to_nat(param, width);
                nat_to_le_bytes(if bv >= pv { bv } else { pv }, width)
            }
        },
        ByteMutation::MinUnsigned { width } => match current {
            None => nat_to_le_bytes(le_bytes_to_nat(param, width), width),
            Some(b) => {
                let bv = le_bytes_to_nat(b, width);
                let pv = le_bytes_to_nat(param, width);
                nat_to_le_bytes(if bv <= pv { bv } else { pv }, width)
            }
        },
        ByteMutation::AppendIfFits { limit } => {
            let base = match current {
                Some(b) => b,
                None => Seq::empty(),
            };
            if base.len() + param.len() <= limit {
                base + param
            } else {
                base
            }
        }
    }
}

/// Apply a `MapMutation` to a stored `Value`, returning `None` when the target is invalid or overflows.
pub open spec fn apply_map_mutation(stored: Option<Value>, mutation: MapMutation) -> Option<Value> {
    match stored {
        Some(Value::Map(entries)) => match mutation {
            MapMutation::SetField { field, value } => {
                Some(Value::Map(map_put_sorted(entries, field, value)))
            }
            MapMutation::RemoveField { field } => {
                Some(Value::Map(map_remove_sorted(entries, field)))
            }
            MapMutation::AddIntField { field, delta } => match map_lookup(entries, field) {
                Some(Value::Int(cur)) => {
                    let next = cur as int + delta;
                    if i64::MIN as int <= next && next <= i64::MAX as int {
                        Some(Value::Map(map_put_sorted(entries, field, Value::Int(next as i64))))
                    } else {
                        None
                    }
                }
                _ => None,
            },
        },
        _ => None,
    }
}

/// Key targeted by a point-write operation (`Put`, `DeleteKey`, `AtomicBytes`, `MutateMap`), if any.
pub open spec fn op_point_write_key(op: Op) -> Option<RawKey> {
    match op {
        Op::Put { key, .. }
        | Op::DeleteKey { key }
        | Op::AtomicBytes { key, .. }
        | Op::MutateMap { key, .. } => Some(key),
        _ => None,
    }
}

/// Two key ranges overlap iff some key belongs to both.
pub open spec fn ranges_overlap(r1: KeyRange, r2: KeyRange) -> bool {
    exists|k: RawKey| #[trigger] key_in_range(k, r1) && key_in_range(k, r2)
}

/// Check that no key is written twice in `ops` (`spec/08` single-write-per-key rule).
pub open spec fn check_unique_branch_writes(ops: Seq<Op>) -> Option<TxnRefusal> {
    if exists|i: int, j: int|
        0 <= i < j < ops.len()
            && op_point_write_key(#[trigger] ops[i]).is_some()
            && op_point_write_key(ops[i]) == op_point_write_key(#[trigger] ops[j])
    {
        let i = choose|i: int|
            0 <= i < ops.len() && op_point_write_key(#[trigger] ops[i]).is_some()
                && exists|j: int| i < j < ops.len() && op_point_write_key(ops[i]) == op_point_write_key(#[trigger] ops[j]);
        Some(TxnRefusal::DuplicateBranchWrite { key: op_point_write_key(ops[i]).unwrap() })
    } else if exists|i: int, j: int|
        0 <= i < ops.len() && 0 <= j < ops.len()
            && op_point_write_key(#[trigger] ops[i]).is_some()
            && match #[trigger] ops[j] {
                Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
                _ => false,
            }
    {
        let i = choose|i: int|
            0 <= i < ops.len() && op_point_write_key(#[trigger] ops[i]).is_some()
                && exists|j: int| 0 <= j < ops.len() && match #[trigger] ops[j] {
                    Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
                    _ => false,
                };
        Some(TxnRefusal::DuplicateBranchWrite { key: op_point_write_key(ops[i]).unwrap() })
    } else if exists|i: int, j: int|
        0 <= i < j < ops.len()
            && match (#[trigger] ops[i], #[trigger] ops[j]) {
                (Op::DeleteRange { range: r1 }, Op::DeleteRange { range: r2 }) => {
                    ranges_overlap(r1, r2)
                }
                _ => false,
            }
    {
        let (i, j) = choose|i: int, j: int|
            0 <= i < j < ops.len()
                && match (#[trigger] ops[i], #[trigger] ops[j]) {
                    (Op::DeleteRange { range: r1 }, Op::DeleteRange { range: r2 }) => {
                        ranges_overlap(r1, r2)
                    }
                    _ => false,
                };
        match (ops[i], ops[j]) {
            (Op::DeleteRange { range: r1 }, Op::DeleteRange { range: r2 }) => {
                let k = choose|k: RawKey| #[trigger] key_in_range(k, r1) && key_in_range(k, r2);
                Some(TxnRefusal::DuplicateBranchWrite { key: k })
            }
            _ => None,
        }
    } else {
        None
    }
}

/// Pre-validate atomic targets in `ops` against `store` at `commit_ts` so refusals write nothing.
pub open spec fn check_atomic_targets(
    ops: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
) -> Option<TxnRefusal>
    decreases ops.len(),
{
    if ops.len() == 0 {
        None
    } else {
        let rest = check_atomic_targets(ops.subrange(1, ops.len() as int), store, commit_ts);
        match ops[0] {
            Op::AtomicBytes { key, .. } => match visible_value(store, key, commit_ts) {
                None | Some(Value::Bytes(_)) => rest,
                Some(_) => Some(TxnRefusal::InvalidAtomicTarget { key }),
            },
            Op::MutateMap { key, map_mutation } => {
                if apply_map_mutation(visible_value(store, key, commit_ts), map_mutation).is_some() {
                    rest
                } else {
                    Some(TxnRefusal::InvalidAtomicTarget { key })
                }
            }
            _ => rest,
        }
    }
}

/// Write a new value at `key` with updated `create_ts`, `mod_ts` and `version_count`.
pub open spec fn apply_put_event(
    store: Store,
    key: RawKey,
    value: Value,
    commit_ts: Timestamp,
) -> Store {
    let record = match visible_record(store, key, commit_ts) {
        Some(old) => LiveRecord {
            value,
            create_ts: old.create_ts,
            mod_ts: commit_ts,
            version_count: old.version_count + 1,
        },
        None => LiveRecord { value, create_ts: commit_ts, mod_ts: commit_ts, version_count: 1 },
    };
    Store {
        events: store.events.push(StoreEvent {
            ts: commit_ts,
            kind: StoreEventKind::Put { key, record },
        }),
        watermark: store.watermark,
    }
}

/// Apply one validated `Op` to `store` at `commit_ts`, returning the updated store and response.
pub open spec fn apply_single_op(
    op: Op,
    store: Store,
    commit_ts: Timestamp,
) -> (Store, OpResponse) {
    match op {
        Op::Put { key, value } => (apply_put_event(store, key, value, commit_ts), OpResponse::Put),
        Op::DeleteKey { key } => {
            let deleted: nat = if visible_record(store, key, commit_ts).is_some() { 1 } else { 0 };
            let next_store = Store {
                events: store.events.push(StoreEvent {
                    ts: commit_ts,
                    kind: StoreEventKind::Tombstone { key },
                }),
                watermark: store.watermark,
            };
            (next_store, OpResponse::Delete { deleted })
        }
        Op::DeleteRange { range } => {
            let deleted = scan_range(store, range, commit_ts).len();
            let next_store = Store {
                events: store.events.push(StoreEvent {
                    ts: commit_ts,
                    kind: StoreEventKind::RangeTombstone { range },
                }),
                watermark: store.watermark,
            };
            (next_store, OpResponse::Delete { deleted })
        }
        Op::AtomicBytes { key, byte_mutation, param } => {
            let current = match visible_value(store, key, commit_ts) {
                Some(Value::Bytes(b)) => Some(b),
                _ => None,
            };
            let next_bytes = apply_byte_mutation(byte_mutation, current, param);
            (
                apply_put_event(store, key, Value::Bytes(next_bytes), commit_ts),
                OpResponse::Atomic,
            )
        }
        Op::MutateMap { key, map_mutation } => {
            match apply_map_mutation(visible_value(store, key, commit_ts), map_mutation) {
                Some(next_val) => (
                    apply_put_event(store, key, next_val, commit_ts),
                    OpResponse::Atomic,
                ),
                None => (store, OpResponse::Atomic),
            }
        }
        Op::RangeRead { range, limit } => {
            let full = scan_range(store, range, commit_ts);
            let (entries, more) = apply_scan_limit(full, limit);
            (store, OpResponse::Range { entries, more })
        }
    }
}

/// Apply a branch's sequence of operations in order, where `RangeRead` sees earlier writes.
pub open spec fn apply_ops(
    ops: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
) -> (Store, Seq<OpResponse>)
    decreases ops.len(),
{
    if ops.len() == 0 {
        (store, Seq::empty())
    } else {
        let (mid_store, resp) = apply_single_op(ops[0], store, commit_ts);
        let (final_store, rest_resps) = apply_ops(
            ops.subrange(1, ops.len() as int),
            mid_store,
            commit_ts,
        );
        (final_store, seq![resp] + rest_resps)
    }
}

/// Meaning `⟦t⟧(σ)` of a compare-and-branch transaction at commit timestamp `commit_ts`.
pub open spec fn eval_txn(txn: Txn, store: Store, commit_ts: Timestamp) -> TxnExecResult {
    match check_unique_branch_writes(txn.success) {
        Some(reason) => TxnExecResult::Refused { store, reason },
        None => match check_unique_branch_writes(txn.failure) {
            Some(reason) => TxnExecResult::Refused { store, reason },
            None => match eval_compares(txn.compares, store, commit_ts) {
                ComparesEval::Refused(reason) => TxnExecResult::Refused { store, reason },
                ComparesEval::AllTrue => match check_atomic_targets(txn.success, store, commit_ts) {
                    Some(reason) => TxnExecResult::Refused { store, reason },
                    None => {
                        let (next_store, responses) = apply_ops(txn.success, store, commit_ts);
                        TxnExecResult::Committed {
                            store: next_store,
                            succeeded: true,
                            responses,
                        }
                    }
                },
                ComparesEval::SomeFalse => match check_atomic_targets(txn.failure, store, commit_ts) {
                    Some(reason) => TxnExecResult::Refused { store, reason },
                    None => {
                        let (next_store, responses) = apply_ops(txn.failure, store, commit_ts);
                        TxnExecResult::Committed {
                            store: next_store,
                            succeeded: false,
                            responses,
                        }
                    }
                },
            },
        },
    }
}

/// Simplified two-way formula `(apply(S, σ), true) / (apply(F, σ), false)` from specification 07.
pub open spec fn eval_txn_two_way_spec07(
    txn: Txn,
    store: Store,
    commit_ts: Timestamp,
) -> (Store, bool) {
    if eval_compares(txn.compares, store, commit_ts) == ComparesEval::AllTrue {
        (apply_ops(txn.success, store, commit_ts).0, true)
    } else {
        (apply_ops(txn.failure, store, commit_ts).0, false)
    }
}

// ============================================================================
// 5. Determinism, Non-Interference and Specification Findings
// ============================================================================

/// Helper: stores with identical visible records at `commit_ts` produce identical range scans.
proof fn lemma_scan_range_extensional(
    s1: Store,
    s2: Store,
    range: KeyRange,
    commit_ts: Timestamp,
)
    requires
        forall|k: RawKey| #[trigger] visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts),
    ensures
        scan_range(s1, range, commit_ts) == scan_range(s2, range, commit_ts),
{
    lemma_scan_range_sound_and_complete(s1.events, range, commit_ts, Seq::empty());
    lemma_scan_range_sound_and_complete(s2.events, range, commit_ts, Seq::empty());
    assert forall|k: RawKey|
        #[trigger] scan_entries_lookup(scan_range(s1, range, commit_ts), k)
            == scan_entries_lookup(scan_range(s2, range, commit_ts), k) by {
        lemma_scan_range_sound_and_complete(s1.events, range, commit_ts, k);
        lemma_scan_range_sound_and_complete(s2.events, range, commit_ts, k);
        assert(visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts));
    }
    lemma_sorted_scan_entries_extensional(
        scan_range(s1, range, commit_ts),
        scan_range(s2, range, commit_ts),
    );
}

/// Helper: applying one operation to extensionally equivalent stores produces identical responses and extensionally equivalent post-states.
proof fn lemma_apply_single_op_deterministic(
    op: Op,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        forall|k: RawKey| #[trigger] visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts),
    ensures
        apply_single_op(op, s1, commit_ts).1 == apply_single_op(op, s2, commit_ts).1,
        forall|k: RawKey|
            #[trigger] visible_record(apply_single_op(op, s1, commit_ts).0, k, commit_ts)
                == visible_record(apply_single_op(op, s2, commit_ts).0, k, commit_ts),
{
    match op {
        Op::Put { key, value } => {
            assert(visible_record(s1, key, commit_ts) == visible_record(s2, key, commit_ts));
            let a1 = apply_put_event(s1, key, value, commit_ts);
            let a2 = apply_put_event(s2, key, value, commit_ts);
            assert forall|k: RawKey|
                #[trigger] visible_record(a1, k, commit_ts) == visible_record(a2, k, commit_ts) by {
                assert(a1.events.drop_last() =~= s1.events);
                assert(a2.events.drop_last() =~= s2.events);
                assert(visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts));
            }
        }
        Op::DeleteKey { key } => {
            assert(visible_record(s1, key, commit_ts) == visible_record(s2, key, commit_ts));
            let a1 = apply_single_op(op, s1, commit_ts).0;
            let a2 = apply_single_op(op, s2, commit_ts).0;
            assert forall|k: RawKey|
                #[trigger] visible_record(a1, k, commit_ts) == visible_record(a2, k, commit_ts) by {
                assert(a1.events.drop_last() =~= s1.events);
                assert(a2.events.drop_last() =~= s2.events);
                assert(visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts));
            }
        }
        Op::DeleteRange { range } => {
            lemma_scan_range_extensional(s1, s2, range, commit_ts);
            let a1 = apply_single_op(op, s1, commit_ts).0;
            let a2 = apply_single_op(op, s2, commit_ts).0;
            assert forall|k: RawKey|
                #[trigger] visible_record(a1, k, commit_ts) == visible_record(a2, k, commit_ts) by {
                assert(a1.events.drop_last() =~= s1.events);
                assert(a2.events.drop_last() =~= s2.events);
                assert(visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts));
            }
        }
        Op::AtomicBytes { key, .. } => {
            assert(visible_record(s1, key, commit_ts) == visible_record(s2, key, commit_ts));
            let a1 = apply_single_op(op, s1, commit_ts).0;
            let a2 = apply_single_op(op, s2, commit_ts).0;
            assert forall|k: RawKey|
                #[trigger] visible_record(a1, k, commit_ts) == visible_record(a2, k, commit_ts) by {
                assert(a1.events.drop_last() =~= s1.events);
                assert(a2.events.drop_last() =~= s2.events);
                assert(visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts));
            }
        }
        Op::MutateMap { key, map_mutation } => {
            assert(visible_record(s1, key, commit_ts) == visible_record(s2, key, commit_ts));
            if apply_map_mutation(visible_value(s1, key, commit_ts), map_mutation).is_some() {
                let a1 = apply_single_op(op, s1, commit_ts).0;
                let a2 = apply_single_op(op, s2, commit_ts).0;
                assert forall|k: RawKey|
                    #[trigger] visible_record(a1, k, commit_ts) == visible_record(a2, k, commit_ts) by {
                    assert(a1.events.drop_last() =~= s1.events);
                    assert(a2.events.drop_last() =~= s2.events);
                    assert(visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts));
                }
            }
        }
        Op::RangeRead { range, .. } => {
            lemma_scan_range_extensional(s1, s2, range, commit_ts);
        }
    }
}

/// Applying a branch to stores with identical visible state at `commit_ts` produces identical responses and extensionally equivalent post-states.
pub proof fn lemma_apply_ops_deterministic(
    ops: Seq<Op>,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        forall|k: RawKey| #[trigger] visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts),
    ensures
        apply_ops(ops, s1, commit_ts).1 == apply_ops(ops, s2, commit_ts).1,
        forall|k: RawKey|
            #[trigger] visible_record(apply_ops(ops, s1, commit_ts).0, k, commit_ts)
                == visible_record(apply_ops(ops, s2, commit_ts).0, k, commit_ts),
    decreases ops.len(),
{
    if ops.len() > 0 {
        lemma_apply_single_op_deterministic(ops[0], s1, s2, commit_ts);
        let (m1, _) = apply_single_op(ops[0], s1, commit_ts);
        let (m2, _) = apply_single_op(ops[0], s2, commit_ts);
        lemma_apply_ops_deterministic(ops.subrange(1, ops.len() as int), m1, m2, commit_ts);
    }
}

/// Helper: `eval_compares` is extensionally deterministic over stores with identical watermark, visible records and change history at `commit_ts`.
proof fn lemma_eval_compares_extensional(
    compares: Seq<Compare>,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        s1.watermark == s2.watermark,
        forall|k: RawKey| #[trigger] visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts),
        forall|r: KeyRange, snap: Timestamp|
            #[trigger] events_unchanged_since(s1.events, r, snap, commit_ts)
                == events_unchanged_since(s2.events, r, snap, commit_ts),
    ensures
        eval_compares(compares, s1, commit_ts) == eval_compares(compares, s2, commit_ts),
    decreases compares.len(),
{
    if compares.len() > 0 {
        match compares[0] {
            Compare::Point { key, .. } => {
                assert(visible_record(s1, key, commit_ts) == visible_record(s2, key, commit_ts));
            }
            Compare::Range { range, .. } => {
                lemma_scan_range_extensional(s1, s2, range, commit_ts);
            }
            Compare::UnchangedSince { range, snapshot } => {
                assert(events_unchanged_since(s1.events, range, snapshot, commit_ts)
                    == events_unchanged_since(s2.events, range, snapshot, commit_ts));
            }
        }
        lemma_eval_compares_extensional(compares.subrange(1, compares.len() as int), s1, s2, commit_ts);
    }
}

/// Helper: `check_atomic_targets` is extensionally deterministic over stores with identical visible records at `commit_ts`.
proof fn lemma_check_atomic_targets_extensional(
    ops: Seq<Op>,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        forall|k: RawKey| #[trigger] visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts),
    ensures
        check_atomic_targets(ops, s1, commit_ts) == check_atomic_targets(ops, s2, commit_ts),
    decreases ops.len(),
{
    if ops.len() > 0 {
        match ops[0] {
            Op::AtomicBytes { key, .. } | Op::MutateMap { key, .. } => {
                assert(visible_record(s1, key, commit_ts) == visible_record(s2, key, commit_ts));
            }
            _ => {}
        }
        lemma_check_atomic_targets_extensional(ops.subrange(1, ops.len() as int), s1, s2, commit_ts);
    }
}

/// Evaluating a transaction on stores with identical watermark, visible records and change history at `commit_ts` yields identical outcomes, responses and visible post-states.
pub proof fn lemma_eval_txn_deterministic(
    txn: Txn,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        s1.watermark == s2.watermark,
        forall|k: RawKey| #[trigger] visible_record(s1, k, commit_ts) == visible_record(s2, k, commit_ts),
        forall|r: KeyRange, snap: Timestamp|
            #[trigger] events_unchanged_since(s1.events, r, snap, commit_ts)
                == events_unchanged_since(s2.events, r, snap, commit_ts),
    ensures
        match (eval_txn(txn, s1, commit_ts), eval_txn(txn, s2, commit_ts)) {
            (
                TxnExecResult::Refused { reason: r1, .. },
                TxnExecResult::Refused { reason: r2, .. },
            ) => r1 == r2,
            (
                TxnExecResult::Committed { store: a1, succeeded: ok1, responses: res1 },
                TxnExecResult::Committed { store: a2, succeeded: ok2, responses: res2 },
            ) => ok1 == ok2 && res1 == res2 && forall|k: RawKey|
                #[trigger] visible_record(a1, k, commit_ts) == visible_record(a2, k, commit_ts),
            _ => false,
        },
{
    if check_unique_branch_writes(txn.success).is_none()
        && check_unique_branch_writes(txn.failure).is_none()
    {
        lemma_eval_compares_extensional(txn.compares, s1, s2, commit_ts);
        match eval_compares(txn.compares, s1, commit_ts) {
            ComparesEval::Refused(_) => {}
            ComparesEval::AllTrue => {
                lemma_check_atomic_targets_extensional(txn.success, s1, s2, commit_ts);
                if check_atomic_targets(txn.success, s1, commit_ts).is_none() {
                    lemma_apply_ops_deterministic(txn.success, s1, s2, commit_ts);
                }
            }
            ComparesEval::SomeFalse => {
                lemma_check_atomic_targets_extensional(txn.failure, s1, s2, commit_ts);
                if check_atomic_targets(txn.failure, s1, commit_ts).is_none() {
                    lemma_apply_ops_deterministic(txn.failure, s1, s2, commit_ts);
                }
            }
        }
    }
}

/// Closed-form evaluation of a 1-operation branch without fuel or subrange unfolding.
pub proof fn lemma_apply_ops_single(op: Op, store: Store, commit_ts: Timestamp)
    ensures
        apply_ops(seq![op], store, commit_ts) == (
            apply_single_op(op, store, commit_ts).0,
            seq![apply_single_op(op, store, commit_ts).1],
        ),
{
    reveal_with_fuel(apply_ops, 2);
    assert(seq![op].subrange(1, 1) =~= Seq::<Op>::empty());
}

/// `apply_ops` distributes over operation-sequence concatenation for both store state and responses.
pub proof fn lemma_apply_ops_concat(
    ops1: Seq<Op>,
    ops2: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
)
    ensures
        apply_ops(ops1 + ops2, store, commit_ts) == (
            apply_ops(ops2, apply_ops(ops1, store, commit_ts).0, commit_ts).0,
            apply_ops(ops1, store, commit_ts).1
                + apply_ops(ops2, apply_ops(ops1, store, commit_ts).0, commit_ts).1,
        ),
    decreases ops1.len(),
{
    if ops1.len() == 0 {
        assert(ops1 + ops2 =~= ops2);
        assert(Seq::<OpResponse>::empty() + apply_ops(ops2, store, commit_ts).1
            =~= apply_ops(ops2, store, commit_ts).1);
    } else {
        let rest1 = ops1.subrange(1, ops1.len() as int);
        assert((ops1 + ops2)[0] == ops1[0]);
        assert((ops1 + ops2).subrange(1, (ops1 + ops2).len() as int) =~= rest1 + ops2);
        let (mid, r0) = apply_single_op(ops1[0], store, commit_ts);
        lemma_apply_ops_concat(rest1, ops2, mid, commit_ts);
        assert((seq![r0] + apply_ops(rest1, mid, commit_ts).1)
            + apply_ops(ops2, apply_ops(rest1, mid, commit_ts).0, commit_ts).1
            =~= seq![r0]
                + (apply_ops(rest1, mid, commit_ts).1
                    + apply_ops(ops2, apply_ops(rest1, mid, commit_ts).0, commit_ts).1));
    }
}

/// Any branch containing no `AtomicBytes` or `MutateMap` operations passes `check_atomic_targets`.
pub proof fn lemma_check_atomic_targets_non_atomic(
    ops: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::AtomicBytes { .. } | Op::MutateMap { .. } => false,
                _ => true,
            },
    ensures
        check_atomic_targets(ops, store, commit_ts).is_none(),
    decreases ops.len(),
{
    if ops.len() > 0 {
        assert(match ops[0] {
            Op::AtomicBytes { .. } | Op::MutateMap { .. } => false,
            _ => true,
        });
        let rest = ops.subrange(1, ops.len() as int);
        assert forall|i: int| 0 <= i < rest.len() implies match #[trigger] rest[i] {
            Op::AtomicBytes { .. } | Op::MutateMap { .. } => false,
            _ => true,
        } by {
            assert(rest[i] == ops[i + 1]);
        }
        lemma_check_atomic_targets_non_atomic(rest, store, commit_ts);
    }
}

/// Any sequence of pairwise-distinct `Put` and `DeleteKey` operations passes both `check_unique_branch_writes` and `check_atomic_targets`.
pub proof fn lemma_put_delete_ops_valid(ops: Seq<Op>, store: Store, commit_ts: Timestamp)
    requires
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::Put { .. } | Op::DeleteKey { .. } => true,
                _ => false,
            },
        forall|i: int, j: int|
            0 <= i < j < ops.len()
                ==> op_point_write_key(#[trigger] ops[i]) != op_point_write_key(#[trigger] ops[j]),
    ensures
        check_unique_branch_writes(ops).is_none(),
        check_atomic_targets(ops, store, commit_ts).is_none(),
{
    assert forall|i: int| 0 <= i < ops.len() implies match #[trigger] ops[i] {
        Op::AtomicBytes { .. } | Op::MutateMap { .. } => false,
        _ => true,
    } by {
        assert(match ops[i] {
            Op::Put { .. } | Op::DeleteKey { .. } => true,
            _ => false,
        });
    }
    lemma_check_atomic_targets_non_atomic(ops, store, commit_ts);
    assert forall|i: int, j: int|
        0 <= i < ops.len() && 0 <= j < ops.len() && op_point_write_key(#[trigger] ops[i]).is_some()
        implies !match #[trigger] ops[j] {
            Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
            _ => false,
        } by {
        assert(match ops[j] {
            Op::Put { .. } | Op::DeleteKey { .. } => true,
            _ => false,
        });
    }
    assert forall|i: int, j: int|
        0 <= i < j < ops.len() implies !match (#[trigger] ops[i], #[trigger] ops[j]) {
            (Op::DeleteRange { range: r1 }, Op::DeleteRange { range: r2 }) => ranges_overlap(r1, r2),
            _ => false,
        } by {
        assert(match ops[i] {
            Op::Put { .. } | Op::DeleteKey { .. } => true,
            _ => false,
        });
    }
}

/// Applying operations that never write `target_key` preserves `visible_record(store, target_key, commit_ts)`.
pub proof fn lemma_ops_disjoint_from_key_preserve_record(
    ops: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
    target_key: RawKey,
)
    requires
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::Put { key, .. }
                | Op::DeleteKey { key }
                | Op::AtomicBytes { key, .. }
                | Op::MutateMap { key, .. } => key != target_key,
                Op::DeleteRange { range } => !key_in_range(target_key, range),
                Op::RangeRead { .. } => true,
            },
    ensures
        visible_record(apply_ops(ops, store, commit_ts).0, target_key, commit_ts)
            == visible_record(store, target_key, commit_ts),
    decreases ops.len(),
{
    if ops.len() > 0 {
        let head = ops[0];
        let rest = ops.subrange(1, ops.len() as int);
        let mid = apply_single_op(head, store, commit_ts).0;
        assert(match ops[0] {
            Op::Put { key, .. }
            | Op::DeleteKey { key }
            | Op::AtomicBytes { key, .. }
            | Op::MutateMap { key, .. } => key != target_key,
            Op::DeleteRange { range } => !key_in_range(target_key, range),
            Op::RangeRead { .. } => true,
        });
        match head {
            Op::Put { .. }
            | Op::DeleteKey { .. }
            | Op::DeleteRange { .. }
            | Op::AtomicBytes { .. } => {
                assert(mid.events.drop_last() =~= store.events);
            }
            Op::MutateMap { key, map_mutation } => {
                if apply_map_mutation(visible_value(store, key, commit_ts), map_mutation).is_some()
                {
                    assert(mid.events.drop_last() =~= store.events);
                }
            }
            Op::RangeRead { .. } => {}
        }
        assert forall|i: int| 0 <= i < rest.len() implies match #[trigger] rest[i] {
            Op::Put { key, .. }
            | Op::DeleteKey { key }
            | Op::AtomicBytes { key, .. }
            | Op::MutateMap { key, .. } => key != target_key,
            Op::DeleteRange { range } => !key_in_range(target_key, range),
            Op::RangeRead { .. } => true,
        } by {
            assert(rest[i] == ops[i + 1]);
        }
        lemma_ops_disjoint_from_key_preserve_record(rest, mid, commit_ts, target_key);
    }
}

/// Any transaction refusal leaves the store state completely unchanged (`spec/07` Contract 3 and `spec/08` Invariant 4).
pub proof fn lemma_refused_txn_leaves_store_unchanged(
    txn: Txn,
    store: Store,
    commit_ts: Timestamp,
)
    ensures
        match eval_txn(txn, store, commit_ts) {
            TxnExecResult::Refused { store: after, reason: _ } => after == store,
            TxnExecResult::Committed { .. } => true,
        },
{
}

/// When neither branch nor compare refuses, `eval_txn` agrees identically with specification 07's two-way formula.
pub proof fn lemma_eval_txn_matches_spec07_when_unrefused(
    txn: Txn,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        check_unique_branch_writes(txn.success).is_none(),
        check_unique_branch_writes(txn.failure).is_none(),
        !(eval_compares(txn.compares, store, commit_ts) matches ComparesEval::Refused(_)),
        check_atomic_targets(txn.success, store, commit_ts).is_none(),
        check_atomic_targets(txn.failure, store, commit_ts).is_none(),
    ensures
        match eval_txn(txn, store, commit_ts) {
            TxnExecResult::Committed { store: after, succeeded, responses: _ } => {
                (after, succeeded) == eval_txn_two_way_spec07(txn, store, commit_ts)
            }
            TxnExecResult::Refused { .. } => false,
        },
{
}

/// Counterexample: specification 07's unqualified two-way formula runs `F` on a refused compare instead of writing nothing.
pub proof fn lemma_spec07_two_way_formula_writes_on_refused_compare()
    ensures
        exists|txn: Txn, store: Store, commit_ts: Timestamp, fk: RawKey|
            visible_value(store, fk, commit_ts).is_none()
                && (eval_txn(txn, store, commit_ts) matches TxnExecResult::Refused { store: s_ref, .. }
                    && s_ref == store)
                && visible_value(eval_txn_two_way_spec07(txn, store, commit_ts).0, fk, commit_ts)
                    == Some(Value::Int(99)),
{
    let k_cmp: RawKey = seq![b'k'];
    let fk: RawKey = seq![b'f'];
    let base = empty_store();
    let store = apply_put_event(base, k_cmp, Value::Str(seq![b'a']), 1);
    let commit_ts: Timestamp = 2;

    let cmp = Compare::Point {
        key: k_cmp,
        target: CompareTarget::Value { op: CompareOp::Less, expected: Value::Int(5) },
    };
    let f_op = Op::Put { key: fk, value: Value::Int(99) };
    let txn = Txn { compares: seq![cmp], success: Seq::empty(), failure: seq![f_op] };

    reveal_with_fuel(visible_at, 3);
    assert(k_cmp != fk) by {
        assert(k_cmp[0] != fk[0]);
    }
    assert(store.events.drop_last() =~= Seq::<StoreEvent>::empty());
    assert(visible_value(store, k_cmp, commit_ts) == Some(Value::Str(seq![b'a'])));
    assert(visible_value(store, fk, commit_ts).is_none());

    lemma_put_delete_ops_valid(txn.success, store, commit_ts);
    lemma_put_delete_ops_valid(txn.failure, store, commit_ts);
    reveal_with_fuel(eval_compares, 2);
    assert(txn.compares.subrange(1, 1) =~= Seq::<Compare>::empty());
    lemma_apply_ops_single(f_op, store, commit_ts);
    assert(eval_compares(txn.compares, store, commit_ts)
        == ComparesEval::Refused(TxnRefusal::UnorderedCompare {
            left: ValueKind::Str,
            right: ValueKind::Int,
        }));
    let two_way = eval_txn_two_way_spec07(txn, store, commit_ts);
    assert(visible_value(two_way.0, fk, commit_ts) == Some(Value::Int(99)));
}

/// Events strictly after `snap` do not affect `visible_at` at `snap`.
pub proof fn lemma_visible_at_ignores_future_events(
    prefix: Seq<StoreEvent>,
    later: Seq<StoreEvent>,
    key: RawKey,
    snap: Timestamp,
)
    requires
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snap,
    ensures
        visible_at(prefix + later, key, snap) == visible_at(prefix, key, snap),
    decreases later.len(),
{
    if later.len() == 0 {
        assert(prefix + later =~= prefix);
    } else {
        let later_init = later.drop_last();
        assert((prefix + later).last() == later.last());
        assert((prefix + later).drop_last() =~= prefix + later_init);
        assert(later[later.len() - 1].ts > snap);
        assert forall|i: int| 0 <= i < later_init.len() implies (#[trigger] later_init[i]).ts > snap by {
            assert(later_init[i] == later[i]);
        }
        lemma_visible_at_ignores_future_events(prefix, later_init, key, snap);
    }
}

/// Events strictly after `snap` do not affect `scan_range_at` at `snap`.
pub proof fn lemma_scan_range_ignores_future_events(
    prefix: Seq<StoreEvent>,
    later: Seq<StoreEvent>,
    range: KeyRange,
    snap: Timestamp,
)
    requires
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > snap,
    ensures
        scan_range_at(prefix + later, range, snap) == scan_range_at(prefix, range, snap),
{
    let a = scan_range_at(prefix + later, range, snap);
    let b = scan_range_at(prefix, range, snap);
    lemma_scan_range_sound_and_complete(prefix + later, range, snap, Seq::empty());
    lemma_scan_range_sound_and_complete(prefix, range, snap, Seq::empty());
    assert forall|k: RawKey| #[trigger] scan_entries_lookup(a, k) == scan_entries_lookup(b, k) by {
        lemma_scan_range_sound_and_complete(prefix + later, range, snap, k);
        lemma_scan_range_sound_and_complete(prefix, range, snap, k);
        lemma_visible_at_ignores_future_events(prefix, later, k, snap);
    }
    lemma_sorted_scan_entries_extensional(a, b);
}

/// Applying one operation at `commit_ts > store_last_ts(store)` preserves `store_wf` and appends only events at `commit_ts`.
proof fn lemma_apply_single_op_wf_and_ts(
    op: Op,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        store_wf(store),
        commit_ts > 0,
        commit_ts >= store_last_ts(store),
    ensures
        store_wf(apply_single_op(op, store, commit_ts).0),
        apply_single_op(op, store, commit_ts).0.watermark == store.watermark,
        exists|added: Seq<StoreEvent>|
            apply_single_op(op, store, commit_ts).0.events == store.events + added
                && forall|i: int| 0 <= i < added.len() ==> (#[trigger] added[i]).ts == commit_ts,
{
    let next = apply_single_op(op, store, commit_ts).0;
    if next.events.len() == store.events.len() {
        let added = Seq::<StoreEvent>::empty();
        assert(next.events =~= store.events + added);
    } else {
        let ev = next.events.last();
        let added = seq![ev];
        assert(next.events =~= store.events + added);
        assert(ev.ts == commit_ts);
        if let StoreEventKind::Put { key, record } = ev.kind {
            if let Some(old) = visible_record(store, key, commit_ts) {
                lemma_visible_record_wf(store.events, key, commit_ts);
                assert(old.create_ts > 0 && old.create_ts <= old.mod_ts);
                assert(old.mod_ts <= store_last_ts(store));
            }
        }
        assert forall|i: int, j: int|
            0 <= i < j < next.events.len() implies (#[trigger] next.events[i]).ts
            <= (#[trigger] next.events[j]).ts by {
            if j == next.events.len() - 1 && i < store.events.len() {
                if i < store.events.len() - 1 {
                    assert(store.events[i].ts <= store.events[store.events.len() - 1].ts);
                }
                assert(store.events[store.events.len() - 1].ts == store_last_ts(store));
            }
        }
    }
}

/// Dropping the last event of a well-formed event log preserves `events_wf`.
proof fn lemma_events_wf_drop_last_local(events: Seq<StoreEvent>)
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

/// Every record returned by `visible_at` on a well-formed log came from a well-formed Put event at or below `snap`.
pub proof fn lemma_visible_record_wf(
    events: Seq<StoreEvent>,
    key: RawKey,
    snap: Timestamp,
)
    requires
        events_wf(events),
    ensures
        match visible_at(events, key, snap) {
            Some(rec) => {
                rec.create_ts > 0 && rec.create_ts <= rec.mod_ts && rec.mod_ts <= snap
                    && rec.version_count >= 1
                    && (events.len() > 0 && rec.mod_ts <= events.last().ts)
            }
            None => true,
        },
    decreases events.len(),
{
    if events.len() > 0 {
        let prev = events.drop_last();
        lemma_events_wf_drop_last_local(events);
        lemma_visible_record_wf(prev, key, snap);
        if prev.len() > 0 {
            assert(events[prev.len() - 1] == prev.last());
            assert(events[events.len() - 1] == events.last());
            assert(events[prev.len() - 1].ts <= events[events.len() - 1].ts);
        }
    }
}

/// Applying any sequence of operations at `commit_ts > store_last_ts(store)` preserves `store_wf` and appends only at `commit_ts`.
pub proof fn lemma_apply_ops_wf_and_ts(
    ops: Seq<Op>,
    store: Store,
    commit_ts: Timestamp,
)
    requires
        store_wf(store),
        commit_ts > 0,
        commit_ts >= store_last_ts(store),
    ensures
        store_wf(apply_ops(ops, store, commit_ts).0),
        apply_ops(ops, store, commit_ts).0.watermark == store.watermark,
        exists|added: Seq<StoreEvent>|
            apply_ops(ops, store, commit_ts).0.events == store.events + added
                && forall|i: int| 0 <= i < added.len() ==> (#[trigger] added[i]).ts == commit_ts,
    decreases ops.len(),
{
    if ops.len() == 0 {
        let added = Seq::<StoreEvent>::empty();
        assert(store.events + added =~= store.events);
    } else {
        lemma_apply_single_op_wf_and_ts(ops[0], store, commit_ts);
        let mid = apply_single_op(ops[0], store, commit_ts).0;
        let a1 = choose|a1: Seq<StoreEvent>|
            mid.events == store.events + a1
                && forall|i: int| 0 <= i < a1.len() ==> (#[trigger] a1[i]).ts == commit_ts;
        if mid.events.len() > 0 {
            if a1.len() > 0 {
                assert(mid.events.last() == a1.last());
                assert(a1[a1.len() - 1].ts == commit_ts);
            } else {
                assert(mid.events =~= store.events);
            }
        }
        let rest_ops = ops.subrange(1, ops.len() as int);
        lemma_apply_ops_wf_and_ts(rest_ops, mid, commit_ts);
        let fin = apply_ops(rest_ops, mid, commit_ts).0;
        let a2 = choose|a2: Seq<StoreEvent>|
            fin.events == mid.events + a2
                && forall|i: int| 0 <= i < a2.len() ==> (#[trigger] a2[i]).ts == commit_ts;
        let added = a1 + a2;
        assert(fin.events =~= store.events + added);
        assert forall|i: int| 0 <= i < added.len() implies (#[trigger] added[i]).ts == commit_ts by {
            if i < a1.len() {
                assert(added[i] == a1[i]);
            } else {
                assert(added[i] == a2[i - a1.len()]);
            }
        }
    }
}

/// Committing a transaction at `commit_ts > store_last_ts(store)` preserves `store_wf` and leaves every snapshot `< commit_ts` unchanged.
pub proof fn lemma_commit_preserves_wf_and_past_snapshots(
    txn: Txn,
    store: Store,
    commit_ts: Timestamp,
    snap: Timestamp,
    key: RawKey,
    range: KeyRange,
)
    requires
        store_wf(store),
        commit_ts > store_last_ts(store),
        snap < commit_ts,
    ensures
        match eval_txn(txn, store, commit_ts) {
            TxnExecResult::Committed { store: after, .. }
            | TxnExecResult::Refused { store: after, .. } => {
                store_wf(after)
                    && visible_record(after, key, snap) == visible_record(store, key, snap)
                    && scan_range(after, range, snap) == scan_range(store, range, snap)
            }
        },
{
    match eval_txn(txn, store, commit_ts) {
        TxnExecResult::Refused { .. } => {}
        TxnExecResult::Committed { store: after, succeeded, .. } => {
            let ops = if succeeded { txn.success } else { txn.failure };
            lemma_apply_ops_wf_and_ts(ops, store, commit_ts);
            let added = choose|added: Seq<StoreEvent>|
                after.events == store.events + added
                    && forall|i: int| 0 <= i < added.len() ==> (#[trigger] added[i]).ts == commit_ts;
            assert forall|i: int| 0 <= i < added.len() implies (#[trigger] added[i]).ts > snap by {
                assert(added[i].ts == commit_ts);
            }
            lemma_visible_at_ignores_future_events(store.events, added, key, snap);
            lemma_scan_range_ignores_future_events(store.events, added, range, snap);
        }
    }
}

/// Prefix of committed events with timestamps at or below `ts`.
pub open spec fn events_up_to(events: Seq<StoreEvent>, ts: Timestamp) -> Seq<StoreEvent>
    decreases events.len(),
{
    if events.len() == 0 {
        Seq::empty()
    } else if events.last().ts > ts {
        events_up_to(events.drop_last(), ts)
    } else {
        events
    }
}

/// Prefix of committed events with timestamps strictly below `ts`.
pub open spec fn events_strictly_below(events: Seq<StoreEvent>, ts: Timestamp) -> Seq<StoreEvent>
    decreases events.len(),
{
    if events.len() == 0 {
        Seq::empty()
    } else if events.last().ts >= ts {
        events_strictly_below(events.drop_last(), ts)
    } else {
        events
    }
}

/// When no committed event carries timestamp `ts`, `events_up_to(events, ts)` equals `events_strictly_below(events, ts)`.
proof fn lemma_events_up_to_eq_strictly_below_when_none_at(events: Seq<StoreEvent>, ts: Timestamp)
    requires
        forall|i: int| 0 <= i < events.len() ==> (#[trigger] events[i]).ts != ts,
    ensures
        events_up_to(events, ts) == events_strictly_below(events, ts),
    decreases events.len(),
{
    if events.len() > 0 {
        assert(events[events.len() - 1].ts != ts);
        if events.last().ts > ts {
            let prev = events.drop_last();
            assert forall|i: int| 0 <= i < prev.len() implies (#[trigger] prev[i]).ts != ts by {
                assert(prev[i] == events[i]);
            }
            lemma_events_up_to_eq_strictly_below_when_none_at(prev, ts);
        }
    }
}

/// Evaluating compares at `commit_ts` depends only on the store's events at or below `commit_ts` and its watermark.
pub proof fn lemma_compares_depend_only_on_state_at_or_below_commit_ts(
    compares: Seq<Compare>,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        store_wf(s1),
        store_wf(s2),
        s1.watermark == s2.watermark,
        events_up_to(s1.events, commit_ts) == events_up_to(s2.events, commit_ts),
    ensures
        eval_compares(compares, s1, commit_ts) == eval_compares(compares, s2, commit_ts),
    decreases compares.len(),
{
    lemma_events_up_to_split(s1.events, commit_ts);
    lemma_events_up_to_split(s2.events, commit_ts);
    let pref = events_up_to(s1.events, commit_ts);
    let l1 = choose|l1: Seq<StoreEvent>|
        s1.events == pref + l1
            && forall|i: int| 0 <= i < l1.len() ==> (#[trigger] l1[i]).ts > commit_ts;
    let l2 = choose|l2: Seq<StoreEvent>|
        s2.events == pref + l2
            && forall|i: int| 0 <= i < l2.len() ==> (#[trigger] l2[i]).ts > commit_ts;

    if compares.len() > 0 {
        match compares[0] {
            Compare::Point { key, .. } => {
                lemma_visible_at_ignores_future_events(pref, l1, key, commit_ts);
                lemma_visible_at_ignores_future_events(pref, l2, key, commit_ts);
            }
            Compare::Range { range, .. } => {
                lemma_scan_range_ignores_future_events(pref, l1, range, commit_ts);
                lemma_scan_range_ignores_future_events(pref, l2, range, commit_ts);
            }
            Compare::UnchangedSince { range, snapshot } => {
                lemma_unchanged_since_ignores_future_events(pref, l1, range, snapshot, commit_ts);
                lemma_unchanged_since_ignores_future_events(pref, l2, range, snapshot, commit_ts);
            }
        }
        lemma_compares_depend_only_on_state_at_or_below_commit_ts(
            compares.subrange(1, compares.len() as int),
            s1,
            s2,
            commit_ts,
        );
    }
}

/// Invariant 5 (`spec/08`): because only this transaction writes at `commit_ts`, evaluating compares at `commit_ts` depends only on the store's events strictly below `commit_ts` and its watermark.
pub proof fn lemma_compares_depend_only_on_state_below_commit_ts(
    compares: Seq<Compare>,
    s1: Store,
    s2: Store,
    commit_ts: Timestamp,
)
    requires
        store_wf(s1),
        store_wf(s2),
        s1.watermark == s2.watermark,
        forall|i: int| 0 <= i < s1.events.len() ==> (#[trigger] s1.events[i]).ts != commit_ts,
        forall|i: int| 0 <= i < s2.events.len() ==> (#[trigger] s2.events[i]).ts != commit_ts,
        events_strictly_below(s1.events, commit_ts) == events_strictly_below(s2.events, commit_ts),
    ensures
        eval_compares(compares, s1, commit_ts) == eval_compares(compares, s2, commit_ts),
{
    lemma_events_up_to_eq_strictly_below_when_none_at(s1.events, commit_ts);
    lemma_events_up_to_eq_strictly_below_when_none_at(s2.events, commit_ts);
    lemma_compares_depend_only_on_state_at_or_below_commit_ts(compares, s1, s2, commit_ts);
}

/// Decompose a well-formed event sequence into `events_up_to(events, ts)` followed by events strictly above `ts`.
proof fn lemma_events_up_to_split(events: Seq<StoreEvent>, ts: Timestamp)
    requires
        events_wf(events),
    ensures
        exists|later: Seq<StoreEvent>|
            events == events_up_to(events, ts) + later
                && forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > ts,
    decreases events.len(),
{
    if events.len() == 0 {
        let later = Seq::<StoreEvent>::empty();
        assert(events =~= events_up_to(events, ts) + later);
    } else if events.last().ts <= ts {
        let later = Seq::<StoreEvent>::empty();
        assert(events =~= events_up_to(events, ts) + later);
    } else {
        let prev = events.drop_last();
        lemma_events_wf_drop_last_local(events);
        lemma_events_up_to_split(prev, ts);
        let l0 = choose|l0: Seq<StoreEvent>|
            prev == events_up_to(prev, ts) + l0
                && forall|i: int| 0 <= i < l0.len() ==> (#[trigger] l0[i]).ts > ts;
        let later = l0.push(events.last());
        assert(events =~= prev.push(events.last()));
        assert(events =~= events_up_to(prev, ts) + later);
        assert forall|i: int| 0 <= i < later.len() implies (#[trigger] later[i]).ts > ts by {
            if i < l0.len() {
                assert(later[i] == l0[i]);
            }
        }
    }
}

/// `events_unchanged_since` ignores events strictly above `commit_ts`.
proof fn lemma_unchanged_since_ignores_future_events(
    prefix: Seq<StoreEvent>,
    later: Seq<StoreEvent>,
    range: KeyRange,
    snapshot: Timestamp,
    commit_ts: Timestamp,
)
    requires
        forall|i: int| 0 <= i < later.len() ==> (#[trigger] later[i]).ts > commit_ts,
    ensures
        events_unchanged_since(prefix + later, range, snapshot, commit_ts)
            == events_unchanged_since(prefix, range, snapshot, commit_ts),
    decreases later.len(),
{
    if later.len() == 0 {
        assert(prefix + later =~= prefix);
    } else {
        let later_init = later.drop_last();
        assert((prefix + later).last() == later.last());
        assert((prefix + later).drop_last() =~= prefix + later_init);
        assert(later[later.len() - 1].ts > commit_ts);
        assert forall|i: int| 0 <= i < later_init.len() implies (#[trigger] later_init[i]).ts > commit_ts by {
            assert(later_init[i] == later[i]);
        }
        lemma_unchanged_since_ignores_future_events(
            prefix,
            later_init,
            range,
            snapshot,
            commit_ts,
        );
    }
}

/// Counterexample from specification 01: `AppendIfFits` is not associative, so it cannot fold blindly.
pub proof fn lemma_append_if_fits_not_associative_counterexample()
    ensures
        exists|base: Seq<u8>, x: Seq<u8>, y: Seq<u8>, limit: nat|
            #![auto]
            apply_byte_mutation(
                ByteMutation::AppendIfFits { limit },
                Some(apply_byte_mutation(ByteMutation::AppendIfFits { limit }, Some(base), x)),
                y,
            ) != apply_byte_mutation(ByteMutation::AppendIfFits { limit }, Some(base), x + y),
{
    let base: Seq<u8> = seq![1u8];
    let x: Seq<u8> = seq![2u8];
    let y: Seq<u8> = seq![3u8];
    let limit: nat = 2;
    let step1 = apply_byte_mutation(ByteMutation::AppendIfFits { limit }, Some(base), x);
    assert(step1 =~= seq![1u8, 2u8]);
    let seq_apply = apply_byte_mutation(ByteMutation::AppendIfFits { limit }, Some(step1), y);
    assert(seq_apply =~= seq![1u8, 2u8]);
    let combined = apply_byte_mutation(ByteMutation::AppendIfFits { limit }, Some(base), x + y);
    assert(combined =~= seq![1u8]);
    assert(seq_apply != combined);
}

/// Combine two `ComparesEval` steps sequentially.
pub open spec fn combine_compares_eval(a: ComparesEval, b: ComparesEval) -> ComparesEval {
    match a {
        ComparesEval::Refused(r) => ComparesEval::Refused(r),
        ComparesEval::SomeFalse => match b {
            ComparesEval::Refused(r) => ComparesEval::Refused(r),
            _ => ComparesEval::SomeFalse,
        },
        ComparesEval::AllTrue => b,
    }
}

/// Closed-form 1-element `eval_compares` helper.
pub proof fn lemma_eval_compares_single(c: Compare, store: Store, ts: Timestamp)
    ensures
        eval_compares(seq![c], store, ts) == eval_single_compare(c, store, ts),
{
    let empty_c = Seq::<Compare>::empty();
    assert(seq![c].subrange(1, 1) =~= empty_c);
    assert(eval_compares(empty_c, store, ts) == ComparesEval::AllTrue);
}

/// Closed-form 1-step `eval_compares` prepend helper.
pub proof fn lemma_eval_compares_prepend_one(
    head: Compare,
    tail: Seq<Compare>,
    store: Store,
    ts: Timestamp,
)
    ensures
        eval_compares(seq![head] + tail, store, ts)
            == combine_compares_eval(
                eval_single_compare(head, store, ts),
                eval_compares(tail, store, ts),
            ),
{
    let s = seq![head] + tail;
    assert(s[0] == head);
    assert(s.subrange(1, s.len() as int) =~= tail);
}

/// Closed-form 2-element `eval_compares` helper without `Seq::add`.
pub proof fn lemma_eval_compares_two(c0: Compare, c1: Compare, store: Store, ts: Timestamp)
    ensures
        eval_compares(seq![c0, c1], store, ts)
            == combine_compares_eval(
                eval_single_compare(c0, store, ts),
                eval_single_compare(c1, store, ts),
            ),
{
    assert(seq![c0, c1].subrange(1, 2) == seq![c1]) by {
        assert(seq![c0, c1].subrange(1, 2) =~= seq![c1]);
    }
    lemma_eval_compares_single(c1, store, ts);
}

/// Closed-form 3-element `eval_compares` helper without `Seq::add`.
pub proof fn lemma_eval_compares_three(
    c0: Compare,
    c1: Compare,
    c2: Compare,
    store: Store,
    ts: Timestamp,
)
    ensures
        eval_compares(seq![c0, c1, c2], store, ts)
            == combine_compares_eval(
                eval_single_compare(c0, store, ts),
                combine_compares_eval(
                    eval_single_compare(c1, store, ts),
                    eval_single_compare(c2, store, ts),
                ),
            ),
{
    assert(seq![c0, c1, c2].subrange(1, 3) == seq![c1, c2]) by {
        assert(seq![c0, c1, c2].subrange(1, 3) =~= seq![c1, c2]);
    }
    lemma_eval_compares_two(c1, c2, store, ts);
}

/// Closed-form 4-element `eval_compares` helper without `Seq::add`.
pub proof fn lemma_eval_compares_four(
    c0: Compare,
    c1: Compare,
    c2: Compare,
    c3: Compare,
    store: Store,
    ts: Timestamp,
)
    ensures
        eval_compares(seq![c0, c1, c2, c3], store, ts)
            == combine_compares_eval(
                eval_single_compare(c0, store, ts),
                combine_compares_eval(
                    eval_single_compare(c1, store, ts),
                    combine_compares_eval(
                        eval_single_compare(c2, store, ts),
                        eval_single_compare(c3, store, ts),
                    ),
                ),
            ),
{
    assert(seq![c0, c1, c2, c3].subrange(1, 4) == seq![c1, c2, c3]) by {
        assert(seq![c0, c1, c2, c3].subrange(1, 4) =~= seq![c1, c2, c3]);
    }
    lemma_eval_compares_three(c1, c2, c3, store, ts);
}

/// Congruence of `eval_txn` when two transactions have equal `eval_compares` results and identical `success` and `failure` branches.
pub proof fn lemma_eval_txn_compares_congruent(t1: Txn, t2: Txn, store: Store, ts: Timestamp)
    requires
        eval_compares(t1.compares, store, ts) == eval_compares(t2.compares, store, ts),
        t1.success == t2.success,
        t1.failure == t2.failure,
    ensures
        eval_txn(t1, store, ts) == eval_txn(t2, store, ts),
{
}

/// Branch-validity helper for sequences of non-atomic ops with pairwise distinct point-write keys, point writes outside every `DeleteRange`, and at most one `DeleteRange`.
pub proof fn lemma_disjoint_point_and_range_ops_valid(ops: Seq<Op>, store: Store, ts: Timestamp)
    requires
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::AtomicBytes { .. } | Op::MutateMap { .. } => false,
                _ => true,
            },
        forall|i: int, j: int|
            0 <= i < j < ops.len() ==> !(op_point_write_key(#[trigger] ops[i]).is_some()
                && op_point_write_key(ops[i]) == op_point_write_key(#[trigger] ops[j])),
        forall|i: int, j: int|
            0 <= i < ops.len() && 0 <= j < ops.len() && op_point_write_key(#[trigger] ops[i]).is_some()
                ==> !match #[trigger] ops[j] {
                    Op::DeleteRange { range } => key_in_range(op_point_write_key(ops[i]).unwrap(), range),
                    _ => false,
                },
        forall|i: int, j: int|
            0 <= i < j < ops.len() ==> !match (#[trigger] ops[i], #[trigger] ops[j]) {
                (Op::DeleteRange { .. }, Op::DeleteRange { .. }) => true,
                _ => false,
            },
    ensures
        check_unique_branch_writes(ops).is_none(),
        check_atomic_targets(ops, store, ts).is_none(),
{
    assert forall|i: int, j: int|
        0 <= i < j < ops.len() implies !match (#[trigger] ops[i], #[trigger] ops[j]) {
            (Op::DeleteRange { range: r1 }, Op::DeleteRange { range: r2 }) => {
                ranges_overlap(r1, r2)
            }
            _ => false,
        } by {}
    lemma_check_atomic_targets_non_atomic(ops, store, ts);
}

/// Read-only `RangeRead` sequences leave the store untouched without unfolding `scan_range`.
pub proof fn lemma_range_reads_preserve_store(ops: Seq<Op>, store: Store, ts: Timestamp)
    requires
        forall|i: int|
            0 <= i < ops.len() ==> match #[trigger] ops[i] {
                Op::RangeRead { .. } => true,
                _ => false,
            },
    ensures
        apply_ops(ops, store, ts).0 == store,
    decreases ops.len(),
{
    if ops.len() > 0 {
        let rest = ops.subrange(1, ops.len() as int);
        assert(match ops[0] { Op::RangeRead { .. } => true, _ => false });
        assert forall|i: int| 0 <= i < rest.len() implies match #[trigger] rest[i] {
            Op::RangeRead { .. } => true,
            _ => false,
        } by {
            assert(rest[i] == ops[i + 1]);
        }
        lemma_range_reads_preserve_store(rest, store, ts);
    }
}

/// When `txn.compares` has at least two elements, its second compare evaluates to `SomeFalse`, and `txn.failure` preserves `store`, `eval_txn` never commits `succeeded: true` and always returns `store`.
pub proof fn lemma_second_compare_false_leaves_store_unchanged(
    txn: Txn,
    store: Store,
    ts: Timestamp,
)
    requires
        txn.compares.len() >= 2,
        eval_single_compare(txn.compares[1], store, ts) == ComparesEval::SomeFalse,
        apply_ops(txn.failure, store, ts).0 == store,
    ensures
        match eval_txn(txn, store, ts) {
            TxnExecResult::Committed { store: final_store, succeeded, .. } => {
                !succeeded && final_store == store
            }
            TxnExecResult::Refused { store: final_store, .. } => {
                final_store == store
            }
        },
{
    let c0 = txn.compares[0];
    let c1 = txn.compares[1];
    let rest = txn.compares.subrange(2, txn.compares.len() as int);
    assert(txn.compares =~= seq![c0] + (seq![c1] + rest));
    lemma_eval_compares_prepend_one(c0, seq![c1] + rest, store, ts);
    lemma_eval_compares_prepend_one(c1, rest, store, ts);
}

} // verus!
