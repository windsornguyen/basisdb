//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Differential test of snapshot visibility against a reference model.
//!
//! Hegel drives `Store` through random transactions over a few keys,
//! snapshot reads with and without pins, event replays and compaction. The
//! model keeps only the history of transactions and what the store
//! answered, and replays it from scratch for every read, so it shares no
//! versioning, compare or compaction code with the store. Each answer the
//! store gives, accepted or refused, must equal the model's.

// Hegel's rules take their `TestCase` by value.
#![allow(clippy::needless_pass_by_value, clippy::expect_used)]

mod reference;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, RangeBounds};

use hegel::TestCase;
use hegel::generators as gs;

use basisdb_mvcc::{
    Compare, CompareResult, Conflict, Event, Events, KeyRange, KeyRef, KeyValue, MAX_VALUE_BYTES,
    Mutation, Op, OrderedF64, Page, PathSeg, Pin, Record, Response, Store, Target, Txn, TxnOutcome,
    Value, Version, VersionError,
};

// Few keys, so transactions collide on keys and compares often hold.
const KEYS: u8 = 8;

fn key(index: u8) -> Vec<u8> {
    vec![b'k', index]
}

/// One apply as the store received it, and what the store answered.
struct Batch {
    version: Version,
    txn: Txn,
    result: Result<TxnOutcome, Conflict>,
}

/// Each live key's latest value.
type State = BTreeMap<Vec<u8>, KeyValue>;

/// The model's answer to one apply: the state after it, the outcome and
/// the events it wrote, or the conflict.
fn run(
    state: &State,
    last: Version,
    version: Version,
    txn: &Txn,
) -> Result<(State, TxnOutcome, Vec<Event>), Conflict> {
    if version <= last {
        return Err(Conflict::VersionNotIncreasing { version, last });
    }
    for branch in [&txn.success, &txn.failure] {
        for (index, op) in branch.iter().enumerate() {
            if let Op::PutRef { key, .. } = op
                && !matches!(branch[..index].get(key.op as usize), Some(Op::CounterAdd { .. }))
            {
                return Err(Conflict::InvalidReference { index, op: key.op });
            }
        }
    }
    for branch in [&txn.success, &txn.failure] {
        check_model_keys(branch, &BTreeMap::new())?;
    }
    let mut succeeded = true;
    for compare in &txn.compares {
        succeeded &= holds(state, compare)?;
    }
    let ops = if succeeded { &txn.success } else { &txn.failure };
    let mut counters = BTreeMap::new();
    let mut keys = BTreeMap::new();
    for (index, op) in ops.iter().enumerate() {
        match op {
            Op::CounterAdd { key, delta } => {
                let base = match state.get(key).map(|kv| &kv.record.value) {
                    None => 0,
                    Some(Value::Bytes(bytes)) if bytes.len() == 8 => {
                        bytes.iter().rev().fold(0_i128, |n, byte| n * 256 + i128::from(*byte))
                    }
                    _ => return Err(Conflict::InvalidCounter { key: key.clone() }),
                };
                let total = u64::try_from(base + i128::from(*delta))
                    .map_err(|_| Conflict::CounterOverflow { key: key.clone() })?;
                counters.insert(index, total);
            }
            Op::PutRef { key, .. } => {
                let total = i128::from(counters[&(key.op as usize)]) + i128::from(key.offset);
                let total =
                    u64::try_from(total).map_err(|_| Conflict::ReferenceOverflow { op: key.op })?;
                let mut concrete = key.prefix.clone();
                for position in (0..8).rev() {
                    concrete.push((total >> (8 * position)).to_le_bytes()[0]);
                }
                keys.insert(index, concrete);
            }
            _ => {}
        }
    }
    check_model_keys(ops, &keys)?;
    for op in ops {
        let Op::Atomic { key, .. } = op else { continue };
        if state.get(key).is_some_and(|kv| !matches!(kv.record.value, Value::Bytes(_))) {
            return Err(Conflict::NotBytes { key: key.clone() });
        }
    }
    let mut next = state.clone();
    let mut events = Vec::new();
    let mut responses = Vec::new();
    for (index, op) in ops.iter().cloned().enumerate() {
        let response = match op {
            Op::Atomic { key, mutation, param } => {
                // The check above leaves only bytes or an absent key.
                let current = next.get(&key).and_then(|kv| match &kv.record.value {
                    Value::Bytes(bytes) => Some(bytes.clone()),
                    _ => None,
                });
                let value = Value::Bytes(mutated(mutation, current.as_deref(), &param));
                put(&mut next, &mut events, key, value, version);
                Response::Atomic
            }
            Op::Put { key, value } => {
                put(&mut next, &mut events, key, value, version);
                Response::Put
            }
            Op::CounterAdd { key, .. } => {
                let total = counters[&index];
                put(
                    &mut next,
                    &mut events,
                    key,
                    Value::Bytes(total.to_le_bytes().to_vec()),
                    version,
                );
                Response::CounterAdd(total)
            }
            Op::PutRef { value, .. } => {
                let key = keys[&index].clone();
                put(&mut next, &mut events, key.clone(), value, version);
                Response::PutRef(key)
            }
            Op::DeleteRange { keys } => {
                let doomed: Vec<Vec<u8>> =
                    next.keys().filter(|key| keys.contains(*key)).cloned().collect();
                for key in &doomed {
                    next.remove(key);
                    events.push(Event { key: key.clone(), revision: version, record: None });
                }
                Response::DeleteRange { deleted: doomed.len() as u64 }
            }
            Op::Range { keys, limit } => Response::Range(page(&next, &keys, limit)),
            Op::JsonUpdate { .. } | Op::PutRefPatched { .. } => {
                unreachable!("model does not generate JSON updates")
            }
        };
        responses.push(response);
    }
    events.sort_by(|a, b| a.key.cmp(&b.key));
    Ok((next, TxnOutcome { succeeded, responses, events: events.clone() }, events))
}

fn check_model_keys(ops: &[Op], generated: &BTreeMap<usize, Vec<u8>>) -> Result<(), Conflict> {
    let mut puts = BTreeSet::new();
    for (index, op) in ops.iter().enumerate() {
        let key = match op {
            Op::Put { key, .. } | Op::Atomic { key, .. } | Op::CounterAdd { key, .. } => key,
            Op::PutRef { .. } if generated.contains_key(&index) => &generated[&index],
            _ => continue,
        };
        let deleted =
            ops.iter().any(|op| matches!(op, Op::DeleteRange { keys } if keys.contains(key)));
        if deleted || !puts.insert(key) {
            return Err(Conflict::DuplicateKey { key: key.clone() });
        }
    }
    Ok(())
}

/// etcd: every live key in the range must pass. A range with no live key
/// compares as zeroed metadata and fails every value compare. Ordering
/// values of two kinds is refused whichever key or compare meets it first.
fn holds(state: &State, compare: &Compare) -> Result<bool, Conflict> {
    let found: Vec<&KeyValue> =
        state.iter().filter(|(key, _)| compare.keys.contains(*key)).map(|(_, kv)| kv).collect();
    if found.is_empty() {
        let ordering = match &compare.target {
            Target::Value(_) | Target::Field { .. } => return Ok(false),
            Target::Version(expected) | Target::Create(expected) | Target::Mod(expected) => {
                0.cmp(expected)
            }
        };
        return passes(compare.result, Ok(ordering));
    }
    let mut held = true;
    for kv in found {
        let ordering = match &compare.target {
            Target::Field { path, value } => {
                let Some(selected) = select(&kv.record.value, path) else {
                    held = false;
                    continue;
                };
                order(selected, value)
            }
            Target::Value(expected) => order(&kv.record.value, expected),
            Target::Version(expected) => Ok(kv.record.version.cmp(expected)),
            Target::Create(expected) => Ok(kv.record.create_revision.cmp(expected)),
            Target::Mod(expected) => Ok(kv.mod_revision.cmp(expected)),
        };
        held &= passes(compare.result, ordering)?;
    }
    Ok(held)
}

fn select<'a>(value: &'a Value, path: &[PathSeg]) -> Option<&'a Value> {
    let mut selected = value;
    for segment in path {
        selected = match (selected, segment) {
            (Value::Map(fields), PathSeg::Key(key)) => fields.get(key)?,
            (Value::List(values), PathSeg::Index(index)) => values.get(*index)?,
            _ => return None,
        };
    }
    Some(selected)
}

/// Ints and floats order by the exact reference, other kinds only among themselves.
fn order(stored: &Value, target: &Value) -> Result<std::cmp::Ordering, Conflict> {
    match (stored, target) {
        (Value::Int(int), Value::Float(float)) => Ok(reference::order_exact(*int, float.get())),
        (Value::Float(float), Value::Int(int)) => {
            Ok(reference::order_exact(*int, float.get()).reverse())
        }
        // Floats compare as numbers, so -0 equals +0, and NaNs keep the total order.
        (Value::Float(a), Value::Float(b)) => {
            Ok(a.get().partial_cmp(&b.get()).unwrap_or_else(|| a.get().total_cmp(&b.get())))
        }
        _ if stored.kind() == target.kind() => Ok(stored.cmp(target)),
        _ => Err(Conflict::Unordered { stored: stored.kind(), target: target.kind() }),
    }
}

fn passes(
    result: CompareResult,
    ordering: Result<std::cmp::Ordering, Conflict>,
) -> Result<bool, Conflict> {
    match result {
        CompareResult::Equal => Ok(ordering.is_ok_and(std::cmp::Ordering::is_eq)),
        CompareResult::NotEqual => Ok(!ordering.is_ok_and(std::cmp::Ordering::is_eq)),
        CompareResult::Greater => Ok(ordering?.is_gt()),
        CompareResult::Less => Ok(ordering?.is_lt()),
    }
}

fn page(state: &State, keys: &KeyRange, limit: usize) -> Page {
    let kvs: Vec<KeyValue> =
        state.iter().filter(|(key, _)| keys.contains(*key)).map(|(_, kv)| kv.clone()).collect();
    let more = kvs.len() > limit;
    Page { kvs: kvs.into_iter().take(limit).collect(), more }
}

/// Accepted versions only increase, so replaying the accepted batches at or
/// below `at` in history order rebuilds the snapshot at `at`, and every
/// event up to it.
fn replay(history: &[Batch], at: Version) -> (State, Vec<Event>) {
    let mut state = State::new();
    let mut events = Vec::new();
    let mut last = 0;
    for batch in history.iter().filter(|batch| batch.result.is_ok() && batch.version <= at) {
        let (next, _, written) = run(&state, last, batch.version, &batch.txn)
            .expect("a batch the store accepted replays");
        state = next;
        events.extend(written);
        last = batch.version;
    }
    (state, events)
}

fn draw_index(tc: &TestCase, max: u8) -> u8 {
    tc.draw(gs::integers::<u8>().min_value(0).max_value(max))
}

fn draw_key(tc: &TestCase) -> Vec<u8> {
    key(draw_index(tc, KEYS - 1))
}

fn draw_version(tc: &TestCase, min: Version, max: Version) -> Version {
    tc.draw(gs::integers::<Version>().min_value(min).max_value(max))
}

/// Few distinct values, so value compares sometimes hold.
fn draw_value(tc: &TestCase) -> Value {
    match draw_index(tc, 5) {
        0 => Value::Null,
        1 => Value::Int(tc.draw(gs::integers::<i64>().min_value(-1).max_value(1))),
        2 => Value::Bytes(vec![draw_index(tc, 1)]),
        3 => Value::Float(OrderedF64::new(
            [-0.0, 0.0, 0.5, f64::NAN, -f64::NAN][usize::from(draw_index(tc, 4))],
        )),
        4 => Value::Map(BTreeMap::from([(
            "account".to_owned(),
            Value::Map(BTreeMap::from([(
                "balance".to_owned(),
                Value::Int(i64::from(draw_index(tc, 20))),
            )])),
        )])),
        _ => Value::List(vec![Value::Str("x".to_owned())]),
    }
}

/// Mostly one key, sometimes a range that may be empty or inverted.
fn draw_range(tc: &TestCase) -> KeyRange {
    let low = key(draw_index(tc, KEYS));
    if draw_index(tc, 2) == 0 {
        return (Bound::Included(low.clone()), Bound::Included(low));
    }
    let high = key(draw_index(tc, KEYS));
    match draw_index(tc, 3) {
        0 => (Bound::Included(low), Bound::Excluded(high)),
        1 => (Bound::Excluded(low), Bound::Included(high)),
        2 => (Bound::Included(low), Bound::Unbounded),
        _ => (Bound::Unbounded, Bound::Unbounded),
    }
}

fn draw_limit(tc: &TestCase) -> usize {
    match draw_index(tc, 3) {
        3 => usize::MAX,
        limit => usize::from(limit),
    }
}

fn draw_op(tc: &TestCase) -> Op {
    match draw_index(tc, 9) {
        0..=3 => Op::Put { key: draw_key(tc), value: draw_value(tc) },
        8 | 9 => draw_atomic(tc),
        4 | 5 => Op::DeleteRange { keys: draw_range(tc) },
        _ => Op::Range { keys: draw_range(tc), limit: draw_limit(tc) },
    }
}

fn draw_branch(tc: &TestCase) -> Vec<Op> {
    if draw_index(tc, 2) != 0 {
        return (0..draw_index(tc, 3)).map(|_| draw_op(tc)).collect();
    }
    let key = if tc.draw(gs::booleans()) { draw_key(tc) } else { b"head".to_vec() };
    let delta = if draw_index(tc, 5) == 0 { u64::MAX } else { u64::from(draw_index(tc, 5)) };
    let mut ops = vec![Op::CounterAdd { key, delta }];
    for _ in 0..=draw_index(tc, 3) {
        let op = u32::from(draw_index(tc, 4) == 0);
        let offset = i64::from(draw_index(tc, 5)) - 3;
        ops.push(Op::PutRef {
            key: KeyRef { prefix: b"seq/".to_vec(), op, offset },
            value: draw_value(tc),
        });
    }
    if tc.draw(gs::booleans()) {
        ops.push(draw_op(tc));
    }
    ops
}

fn put(next: &mut State, events: &mut Vec<Event>, key: Vec<u8>, value: Value, version: Version) {
    let record = match next.get(&key) {
        Some(old) => Record {
            value,
            create_revision: old.record.create_revision,
            version: old.record.version + 1,
        },
        None => Record { value, create_revision: version, version: 1 },
    };
    let kv = KeyValue { key: key.clone(), mod_revision: version, record };
    events.push(Event { key: key.clone(), revision: version, record: Some(kv.record.clone()) });
    next.insert(key, kv);
}

/// Parameters up to 8 bytes, so the model computes each mutation as plain integer arithmetic.
fn draw_atomic(tc: &TestCase) -> Op {
    let mutation = [Mutation::Add, Mutation::Max, Mutation::Min, Mutation::AppendIfFits]
        [usize::from(draw_index(tc, 3))];
    let len = usize::from(draw_index(tc, 8));
    let param = (0..len).map(|_| tc.draw(gs::integers::<u8>())).collect();
    Op::Atomic { key: draw_key(tc), mutation, param }
}

/// The value a mutation leaves, computed independently of the store's bytewise code.
fn mutated(mutation: Mutation, current: Option<&[u8]>, param: &[u8]) -> Vec<u8> {
    let width = param.len();
    let as_int = |bytes: &[u8]| -> u128 {
        bytes.iter().take(width).enumerate().map(|(i, byte)| u128::from(*byte) << (8 * i)).sum()
    };
    let to_bytes = |number: u128| -> Vec<u8> { number.to_le_bytes()[..width].to_vec() };
    let modulus = 1_u128 << (8 * width);
    match (mutation, current) {
        (Mutation::Max | Mutation::Min, None) => param.to_vec(),
        (Mutation::Add, current) => {
            to_bytes((as_int(current.unwrap_or_default()) + as_int(param)) % modulus)
        }
        (Mutation::Max, Some(current)) => to_bytes(as_int(current).max(as_int(param))),
        (Mutation::Min, Some(current)) => to_bytes(as_int(current).min(as_int(param))),
        (Mutation::AppendIfFits, current) => {
            let current = current.unwrap_or_default();
            if current.len() + param.len() > MAX_VALUE_BYTES {
                return current.to_vec();
            }
            [current, param].concat()
        }
    }
}

fn draw_result(tc: &TestCase) -> CompareResult {
    [CompareResult::Equal, CompareResult::NotEqual, CompareResult::Greater, CompareResult::Less]
        [usize::from(draw_index(tc, 3))]
}

/// The target mostly copies a live key's field, so equality often holds.
fn draw_compare(tc: &TestCase, latest: &State, last: Version) -> Compare {
    let keys = draw_range(tc);
    let found = latest.iter().find(|(key, _)| keys.contains(*key)).map(|(_, kv)| kv);
    let copy = draw_index(tc, 3) != 0;
    let target = match (draw_index(tc, 3), found) {
        (0, Some(kv)) if copy => Target::Version(kv.record.version),
        (1, Some(kv)) if copy => Target::Create(kv.record.create_revision),
        (2, Some(kv)) if copy => Target::Mod(kv.mod_revision),
        (_, Some(kv)) if copy => Target::Value(kv.record.value.clone()),
        (0, _) => Target::Version(draw_version(tc, 0, 2)),
        (1, _) => Target::Create(draw_version(tc, 0, last + 1)),
        (2, _) => Target::Mod(draw_version(tc, 0, last + 1)),
        _ => Target::Value(draw_value(tc)),
    };
    let target = if tc.draw(gs::booleans()) {
        let path = match draw_index(tc, 3) {
            0 => vec![],
            1 => vec![PathSeg::Key("account".to_owned()), PathSeg::Key("balance".to_owned())],
            2 => vec![PathSeg::Index(0)],
            _ => vec![PathSeg::Key("absent".to_owned())],
        };
        Target::Field { path, value: draw_value(tc) }
    } else {
        target
    };
    let result =
        if copy && tc.draw(gs::booleans()) { CompareResult::Equal } else { draw_result(tc) };
    Compare { keys, target, result }
}

fn all_keys() -> KeyRange {
    (Bound::Unbounded, Bound::Unbounded)
}

struct Model {
    // Pins borrow the store, so the store outlives the test case.
    store: &'static Store,
    history: Vec<Batch>,
    /// The last version the store accepted.
    last: Version,
    watermark: Version,
    pins: Vec<Pin<'static>>,
}

impl Model {
    fn new() -> Self {
        Model {
            store: Box::leak(Box::new(Store::new())),
            history: Vec::new(),
            last: 0,
            watermark: 0,
            pins: Vec::new(),
        }
    }

    fn draw_pin(&self, tc: &TestCase) -> &Pin<'static> {
        tc.assume(!self.pins.is_empty());
        &self.pins[tc.draw(gs::integers::<usize>().min_value(0).max_value(self.pins.len() - 1))]
    }

    /// Mostly a version reads may use, sometimes one below the watermark or
    /// past the last applied version.
    fn draw_read_version(&self, tc: &TestCase) -> Version {
        match draw_index(tc, 5) {
            0 => draw_version(tc, 0, self.last + 1),
            1 => self.last,
            _ => draw_version(tc, self.watermark, self.last),
        }
    }

    /// What a read at `at` must answer when it is refused.
    fn refusal(&self, at: Version) -> Option<VersionError> {
        if at > self.last {
            return Some(VersionError::Future { requested: at, applied: self.last });
        }
        (at < self.watermark)
            .then_some(VersionError::Compacted { requested: at, watermark: self.watermark })
    }

    /// Everything a refused apply could have changed.
    fn dump(&self) -> (Version, Page, Vec<Event>) {
        let page =
            self.store.scan(&all_keys(), self.last, usize::MAX).expect("the last version reads");
        let events = self
            .store
            .events(&all_keys(), self.watermark + 1..=Version::MAX)
            .expect("events above the watermark");
        (self.store.applied(), page, events)
    }

    /// Every key through the pin must read as the model's snapshot.
    fn check_pin(&self, pin: &Pin<'static>) {
        let (snapshot, _) = replay(&self.history, pin.version());
        for index in 0..KEYS {
            let key = key(index);
            assert_eq!(
                pin.get(&key).as_ref(),
                snapshot.get(&key),
                "pinned get {key:?} at {}",
                pin.version()
            );
        }
    }
}

#[hegel::state_machine]
impl Model {
    /// Apply a transaction. One draw in eight reuses an old version, which
    /// the store must refuse.
    #[rule(weight = 4.0)]
    fn apply(&mut self, tc: TestCase) {
        let version = if self.last > 0 && draw_index(&tc, 7) == 0 {
            draw_version(&tc, 1, self.last)
        } else {
            self.last + draw_version(&tc, 1, 3)
        };
        let (latest, _) = replay(&self.history, self.last);
        let txn = Txn {
            compares: (0..draw_index(&tc, 2))
                .map(|_| draw_compare(&tc, &latest, self.last))
                .collect(),
            success: draw_branch(&tc),
            failure: draw_branch(&tc),
        };

        let expected = run(&latest, self.last, version, &txn).map(|(_, outcome, _)| outcome);
        let before = self.dump();
        let result = self.store.apply(version, txn.clone(), Events::Collect);
        assert_eq!(result, expected, "apply at version {version} disagrees with the model");
        if result.is_err() {
            assert_eq!(
                self.dump(),
                before,
                "a refused apply at version {version} changed the store"
            );
        } else {
            self.last = version;
        }
        self.history.push(Batch { version, txn, result });

        let (latest, _) = replay(&self.history, self.last);
        for index in 0..KEYS {
            let key = key(index);
            let read = self.store.get(&key, self.last).expect("the last version reads");
            assert_eq!(read.as_ref(), latest.get(&key), "latest {key:?}");
        }
    }

    #[rule(weight = 3.0)]
    fn get(&mut self, tc: TestCase) {
        let at = self.draw_read_version(&tc);
        let key = draw_key(&tc);
        let expected = match self.refusal(at) {
            Some(refusal) => Err(refusal),
            None => Ok(replay(&self.history, at).0.get(&key).cloned()),
        };
        assert_eq!(self.store.get(&key, at), expected, "get {key:?} at version {at}");
    }

    #[rule(weight = 2.0)]
    fn scan(&mut self, tc: TestCase) {
        let at = self.draw_read_version(&tc);
        let range = draw_range(&tc);
        let limit = draw_limit(&tc);
        let expected = match self.refusal(at) {
            Some(refusal) => Err(refusal),
            None => Ok(page(&replay(&self.history, at).0, &range, limit)),
        };
        let actual = self.store.scan(&range, at, limit);
        assert_eq!(actual, expected, "scan {range:?} limit {limit} at version {at}");
    }

    #[rule(weight = 1.0)]
    fn events(&mut self, tc: TestCase) {
        let start = draw_version(&tc, self.watermark, self.last + 2);
        let end = draw_version(&tc, start.saturating_sub(1), self.last + 2);
        let range = draw_range(&tc);
        let expected = if start <= self.watermark {
            Err(VersionError::Compacted { requested: start, watermark: self.watermark })
        } else {
            let (_, events) = replay(&self.history, self.last);
            Ok(events
                .into_iter()
                .filter(|event| (start..=end).contains(&event.revision))
                .filter(|event| range.contains(&event.key))
                .collect())
        };
        let actual = self.store.events(&range, start..=end);
        assert_eq!(actual, expected, "events in {range:?} at {start}..={end}");
    }

    /// Pin a version, which must be applied and not compacted.
    #[rule(weight = 2.0)]
    fn pin(&mut self, tc: TestCase) {
        let at = self.draw_read_version(&tc);
        let granted = self.store.pin(at);
        assert_eq!(granted.as_ref().err(), self.refusal(at).as_ref(), "pin {at}");
        if let Ok(pin) = granted {
            self.pins.push(pin);
        }
    }

    #[rule(weight = 2.0)]
    fn unpin(&mut self, tc: TestCase) {
        tc.assume(!self.pins.is_empty());
        let at = tc.draw(gs::integers::<usize>().min_value(0).max_value(self.pins.len() - 1));
        self.pins.swap_remove(at);
    }

    /// A pin reads its snapshot even after the watermark passes it.
    #[rule(weight = 3.0)]
    fn pinned_scan(&mut self, tc: TestCase) {
        let range = draw_range(&tc);
        let limit = draw_limit(&tc);
        let pin = self.draw_pin(&tc);
        let expected = page(&replay(&self.history, pin.version()).0, &range, limit);
        assert_eq!(pin.scan(&range, limit), expected, "pinned scan {range:?} at {}", pin.version());
    }

    /// A store imported from an export at the watermark answers every read
    /// and replay the original does, whatever its sweeps have reclaimed.
    #[rule(weight = 1.0)]
    fn round_trip(&mut self, tc: TestCase) {
        let pin = self.store.pin(self.watermark).expect("the watermark pins");
        let imported = Store::import(self.watermark, self.last, pin.export(self.last))
            .expect("an export imports");
        let at = draw_version(&tc, self.watermark, self.last);
        let range = draw_range(&tc);
        assert_eq!(
            imported.scan(&range, at, usize::MAX),
            self.store.scan(&range, at, usize::MAX),
            "imported scan {range:?} at {at}"
        );
        assert_eq!(
            imported.events(&range, self.watermark + 1..=Version::MAX),
            self.store.events(&range, self.watermark + 1..=Version::MAX),
            "imported events in {range:?}"
        );
        let below = self.watermark.saturating_sub(1);
        assert_eq!(
            imported.get(&key(0), below).err(),
            self.refusal(below),
            "imported read below the watermark"
        );
    }

    /// Advance the watermark. Sometimes below it or past the last version,
    /// which the store must refuse.
    #[rule(weight = 1.0)]
    fn compact(&mut self, tc: TestCase) {
        let below = match draw_index(&tc, 5) {
            0 => draw_version(&tc, 0, self.last + 1),
            _ => draw_version(&tc, self.watermark, self.last),
        };
        let expected = if below > self.last {
            Err(VersionError::Future { requested: below, applied: self.last })
        } else if below < self.watermark {
            Err(VersionError::Compacted { requested: below, watermark: self.watermark })
        } else {
            Ok(())
        };
        assert_eq!(self.store.compact(below), expected, "compact below {below}");
        if expected.is_ok() {
            self.watermark = below;
        }
        assert_eq!(self.store.watermark(), self.watermark, "watermark after compact");
        for pin in &self.pins {
            self.check_pin(pin);
        }
    }
}

#[hegel::test]
fn snapshot_reads_match_the_model(tc: TestCase) {
    hegel::stateful::machine(Model::new()).steps(200).run(tc);
}

/// Invariant: the model orders values as production does, so a run's
/// outcome never depends on which signed zero the generator drew.
/// Witness: the drawn floats, signed zeros and NaNs, ordered pairwise.
#[test]
fn model_orders_floats_as_production_does() {
    let edges = [-0.0, 0.0, 0.5, f64::NAN, -f64::NAN];
    for a in edges {
        for b in edges {
            let expected = a.partial_cmp(&b).unwrap_or_else(|| a.total_cmp(&b));
            let float = |x: f64| Value::Float(OrderedF64::new(x));
            assert_eq!(order(&float(a), &float(b)), Ok(expected), "{a} against {b}");
        }
    }
}
