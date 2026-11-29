//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Differential test of snapshot visibility against a reference model.
//!
//! Hegel drives `Store` through random batches over a few keys, snapshot
//! reads and garbage collection. The model keeps only the history of batches
//! and what the store answered, and replays it from scratch for every read,
//! so it shares no versioning or gc code with the store. Each answer the
//! store gives, accepted or refused, and each read at an active reader's
//! version must equal the model's.

// Hegel's rules take their `TestCase` by value.
#![allow(clippy::needless_pass_by_value, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, RangeBounds};

use hegel::TestCase;
use hegel::generators as gs;

use basisdb_mvcc::{Condition, Conflict, Mutation, OrderedF64, PathSeg, Store, Value, Version};

// Few keys, so batches collide on keys and conditions often hold.
const KEYS: u8 = 8;

fn key(index: u8) -> Vec<u8> {
    vec![b'k', index]
}

/// One apply as the store received it, and what the store answered.
struct Batch {
    version: Version,
    conditions: Vec<Condition>,
    mutations: Vec<Mutation>,
    result: Result<(), Conflict>,
}

/// Each live key's latest value and the version that wrote it.
type State = BTreeMap<Vec<u8>, (Version, Value)>;

/// The model's answer to one apply: the state after it, or the conflict.
fn run(
    state: &State,
    last: Version,
    version: Version,
    conditions: &[Condition],
    mutations: &[Mutation],
) -> Result<State, Conflict> {
    if version <= last {
        return Err(Conflict::VersionNotIncreasing { version, last });
    }
    for condition in conditions {
        match condition {
            Condition::Absent { key } => {
                if let Some((version, _)) = state.get(key) {
                    return Err(Conflict::Exists { key: key.clone(), version: *version });
                }
            }
            Condition::VersionIs { key, version: expected } => {
                let actual = state.get(key).map(|(version, _)| *version);
                if actual != Some(*expected) {
                    let key = key.clone();
                    return Err(Conflict::VersionMismatch { key, expected: *expected, actual });
                }
            }
        }
    }
    let mut next = state.clone();
    for mutation in mutations.iter().cloned() {
        match mutation {
            Mutation::Put { key, value } => {
                next.insert(key, (version, value));
            }
            Mutation::Delete { key } => {
                next.remove(&key);
            }
            Mutation::Patch { key, path, value } => {
                let mut document = document(&next, &key)?;
                document.set(&path, value).map_err(|source| path_error(&key, source))?;
                next.insert(key, (version, document));
            }
            Mutation::Unset { key, path } => {
                let mut document = document(&next, &key)?;
                document.unset(&path).map_err(|source| path_error(&key, source))?;
                next.insert(key, (version, document));
            }
        }
    }
    Ok(next)
}

fn document(state: &State, key: &[u8]) -> Result<Value, Conflict> {
    match state.get(key) {
        Some((_, document @ Value::Map(_))) => Ok(document.clone()),
        _ => Err(Conflict::NotADocument { key: key.to_vec() }),
    }
}

fn path_error(key: &[u8], source: basisdb_mvcc::PathError) -> Conflict {
    Conflict::Path { key: key.to_vec(), source }
}

/// Accepted versions only increase, so replaying the accepted batches at or
/// below `at` in history order rebuilds the snapshot at `at`.
fn replay(history: &[Batch], at: Version) -> (State, Version) {
    let mut state = State::new();
    let mut last = 0;
    for batch in history.iter().filter(|batch| batch.result.is_ok() && batch.version <= at) {
        state = run(&state, last, batch.version, &batch.conditions, &batch.mutations)
            .expect("a batch the store accepted replays");
        last = batch.version;
    }
    (state, last)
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

/// Mostly maps, so patches find a document; depth bounds the tree.
fn draw_value(tc: &TestCase, depth: u8) -> Value {
    let max = if depth == 0 { 3 } else { 7 };
    match draw_index(tc, max) {
        0 => Value::Null,
        1 => Value::Int(tc.draw(gs::integers::<i64>().min_value(-2).max_value(2))),
        2 => Value::Str(["", "x"][usize::from(draw_index(tc, 1))].to_owned()),
        3 => Value::Float(OrderedF64::new(
            [-0.0, 0.0, 1.5, f64::NAN][usize::from(draw_index(tc, 3))],
        )),
        4 => Value::List((0..draw_index(tc, 2)).map(|_| draw_value(tc, depth - 1)).collect()),
        _ => draw_map(tc, depth - 1),
    }
}

fn draw_map(tc: &TestCase, depth: u8) -> Value {
    Value::Map(
        ["a", "b"]
            .into_iter()
            .filter(|_| tc.draw(gs::booleans()))
            .map(|name| (name.to_owned(), draw_value(tc, depth)))
            .collect(),
    )
}

fn draw_path(tc: &TestCase) -> Vec<PathSeg> {
    (0..=draw_index(tc, 1))
        .map(|_| match draw_index(tc, 3) {
            0 => PathSeg::Index(usize::from(draw_index(tc, 1))),
            choice => PathSeg::Key(["a", "b", "c"][usize::from(choice - 1)].to_owned()),
        })
        .collect()
}

/// A map three times in four, so patches usually find a document.
fn draw_document(tc: &TestCase) -> Value {
    if draw_index(tc, 3) == 0 {
        return draw_value(tc, 2);
    }
    draw_map(tc, 1)
}

fn draw_mutation(tc: &TestCase) -> Mutation {
    let key = draw_key(tc);
    match draw_index(tc, 7) {
        0..=2 => Mutation::Put { key, value: draw_document(tc) },
        3 => Mutation::Delete { key },
        4 | 5 => Mutation::Patch { key, path: draw_path(tc), value: draw_value(tc, 1) },
        _ => Mutation::Unset { key, path: draw_path(tc) },
    }
}

struct Model {
    store: Store,
    history: Vec<Batch>,
    /// The last version the store accepted.
    last: Version,
    watermark: Version,
    readers: BTreeSet<Version>,
}

impl Model {
    fn new() -> Self {
        Model {
            store: Store::new(),
            history: Vec::new(),
            last: 0,
            watermark: 0,
            readers: BTreeSet::new(),
        }
    }

    fn draw_reader(&self, tc: &TestCase) -> Version {
        tc.assume(!self.readers.is_empty());
        let at = tc.draw(gs::integers::<usize>().min_value(0).max_value(self.readers.len() - 1));
        *self.readers.iter().nth(at).expect("the position is within the set")
    }

    /// Three conditions in four hold, so most batches get past them.
    fn draw_condition(&self, tc: &TestCase) -> Condition {
        let key = draw_key(tc);
        let (latest, _) = replay(&self.history, Version::MAX);
        let holds = draw_index(tc, 3) != 0;
        match latest.get(&key) {
            Some((version, _)) if holds => Condition::VersionIs { key, version: *version },
            None if holds => Condition::Absent { key },
            _ if tc.draw(gs::booleans()) => Condition::Absent { key },
            _ => Condition::VersionIs { key, version: draw_version(tc, 0, self.last + 1) },
        }
    }

    /// Every key at version `at` must read as the model's snapshot.
    fn check_snapshot(&self, at: Version) {
        let (snapshot, _) = replay(&self.history, at);
        for index in 0..KEYS {
            let key = key(index);
            let expected = snapshot.get(&key).map(|(_, value)| value);
            assert_eq!(self.store.get(&key, at), expected, "get {key:?} at version {at}");
        }
    }
}

#[hegel::state_machine]
impl Model {
    /// Apply a batch. One draw in eight reuses an old version, which the
    /// store must refuse.
    #[rule(weight = 4.0)]
    fn apply(&mut self, tc: TestCase) {
        let version = if self.last > 0 && draw_index(&tc, 7) == 0 {
            draw_version(&tc, 1, self.last)
        } else {
            self.last + draw_version(&tc, 1, 3)
        };
        let conditions: Vec<Condition> =
            (0..draw_index(&tc, 3).saturating_sub(1)).map(|_| self.draw_condition(&tc)).collect();
        let mutations: Vec<Mutation> =
            (0..draw_index(&tc, 3)).map(|_| draw_mutation(&tc)).collect();

        let (latest, last) = replay(&self.history, Version::MAX);
        let expected = run(&latest, last, version, &conditions, &mutations).map(|_| ());
        let before = self.store.clone();
        let result = self.store.apply(version, &conditions, mutations.clone());
        assert_eq!(result, expected, "apply at version {version} disagrees with the model");
        if result.is_err() {
            assert_eq!(
                self.store, before,
                "a refused apply at version {version} changed the store"
            );
        } else {
            self.last = version;
        }
        self.history.push(Batch { version, conditions, mutations, result });

        let (latest, _) = replay(&self.history, Version::MAX);
        for index in 0..KEYS {
            let key = key(index);
            let expected = latest.get(&key).map(|(version, _)| *version);
            assert_eq!(self.store.latest_version(&key), expected, "latest version of {key:?}");
        }
    }

    /// Open a snapshot read at a version gc has not passed, half the time
    /// at the latest version.
    #[rule(weight = 2.0)]
    fn begin_read(&mut self, tc: TestCase) {
        let at = if tc.draw(gs::booleans()) {
            self.last
        } else {
            draw_version(&tc, self.watermark, self.last)
        };
        self.readers.insert(at);
    }

    #[rule(weight = 2.0)]
    fn end_read(&mut self, tc: TestCase) {
        let at = self.draw_reader(&tc);
        self.readers.remove(&at);
    }

    #[rule(weight = 3.0)]
    fn get(&mut self, tc: TestCase) {
        let at = self.draw_reader(&tc);
        let key = draw_key(&tc);
        let (snapshot, _) = replay(&self.history, at);
        let expected = snapshot.get(&key).map(|(_, value)| value);
        assert_eq!(self.store.get(&key, at), expected, "get {key:?} at version {at}");
    }

    #[rule(weight = 2.0)]
    fn scan(&mut self, tc: TestCase) {
        let at = self.draw_reader(&tc);
        let low = draw_index(&tc, KEYS);
        let high = key(tc.draw(gs::integers::<u8>().min_value(low).max_value(KEYS)));
        let low = key(low);
        let range: (Bound<Vec<u8>>, Bound<Vec<u8>>) = match draw_index(&tc, 2) {
            0 => (Bound::Included(low), Bound::Excluded(high)),
            1 => (Bound::Included(low), Bound::Included(high)),
            _ => (Bound::Unbounded, Bound::Unbounded),
        };
        let (snapshot, _) = replay(&self.history, at);
        let expected: Vec<(&[u8], &Value)> = snapshot
            .iter()
            .filter(|(key, _)| range.contains(*key))
            .map(|(key, (_, value))| (key.as_slice(), value))
            .collect();
        let actual: Vec<(&[u8], &Value)> = self.store.scan(range.clone(), at).collect();
        assert_eq!(actual, expected, "scan {range:?} at version {at}");
    }

    /// Advance the watermark, never past the oldest active reader.
    #[rule(weight = 1.0)]
    fn gc(&mut self, tc: TestCase) {
        let ceiling = self.readers.first().copied().unwrap_or(self.last);
        tc.assume(ceiling > self.watermark);
        let watermark = draw_version(&tc, self.watermark + 1, ceiling);
        self.store.gc(watermark);
        self.watermark = watermark;
        for &at in &self.readers {
            self.check_snapshot(at);
        }
    }
}

#[hegel::test]
fn snapshot_reads_match_the_model(tc: TestCase) {
    hegel::stateful::machine(Model::new()).steps(200).run(tc);
}
