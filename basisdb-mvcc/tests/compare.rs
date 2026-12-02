//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Compares order numbers by value and other kinds only among themselves.

// Hegel's tests take their `TestCase` by value, and the draws sit near integers.
#![allow(
    clippy::needless_pass_by_value,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_precision_loss
)]

mod reference;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Bound;

use hegel::TestCase;
use hegel::generators as gs;

use basisdb_mvcc::{
    Compare, CompareResult, Conflict, Events, KeyRange, Op, OrderedF64, PathSeg, Record, Store,
    Target, Txn, Value,
};

const RESULTS: [CompareResult; 4] =
    [CompareResult::Equal, CompareResult::NotEqual, CompareResult::Greater, CompareResult::Less];

const TWO_53: i64 = 1 << 53;

const EDGE_INTS: [i64; 13] = [
    0,
    1,
    -1,
    TWO_53 - 1,
    TWO_53,
    TWO_53 + 1,
    -TWO_53 - 1,
    -TWO_53,
    -TWO_53 + 1,
    i64::MAX,
    i64::MAX - 1,
    i64::MIN,
    i64::MIN + 1,
];

const EDGE_FLOATS: [f64; 20] = [
    0.0,
    -0.0,
    0.5,
    -0.5,
    1.0,
    -1.0,
    f64::NAN,
    -f64::NAN,
    f64::INFINITY,
    f64::NEG_INFINITY,
    9_007_199_254_740_991.0,
    9_007_199_254_740_992.0,
    9_007_199_254_740_994.0,
    -9_007_199_254_740_992.0,
    9_223_372_036_854_775_808.0,
    -9_223_372_036_854_775_808.0,
    f64::MAX,
    f64::MIN,
    f64::MIN_POSITIVE,
    5e-324,
];

fn point(key: &[u8]) -> KeyRange {
    (Bound::Included(key.to_vec()), Bound::Included(key.to_vec()))
}

fn passes(ordering: Ordering, result: CompareResult) -> bool {
    match result {
        CompareResult::Equal => ordering.is_eq(),
        CompareResult::NotEqual => ordering.is_ne(),
        CompareResult::Greater => ordering.is_gt(),
        CompareResult::Less => ordering.is_lt(),
    }
}

fn holds(stored: Value, target: Target, result: CompareResult) -> Result<bool, Conflict> {
    let record = Record { value: stored, create_revision: 1, version: 1 };
    Compare { keys: point(b"k"), target, result }.holds(Some((1, &record)))
}

fn field(name: &str) -> Vec<PathSeg> {
    vec![PathSeg::Key(name.to_owned())]
}

fn document(name: &str, value: Value) -> Value {
    Value::Map(BTreeMap::from([(name.to_owned(), value)]))
}

fn draw_int(tc: &TestCase) -> i64 {
    if tc.draw(gs::booleans()) {
        tc.draw(gs::sampled_from(EDGE_INTS.to_vec()))
    } else {
        tc.draw(gs::integers::<i64>())
    }
}

/// Mostly floats at or beside the integer, where rounding to f64 would decide wrongly.
fn draw_float(tc: &TestCase, int: i64) -> f64 {
    let near = int as f64;
    match tc.draw(gs::integers::<u8>().min_value(0).max_value(4)) {
        0 => tc.draw(gs::sampled_from(EDGE_FLOATS.to_vec())),
        1 => near,
        2 => near.next_up(),
        3 => near.next_down(),
        _ => tc.draw(gs::floats::<f64>()),
    }
}

/// Property: Numbers compare by value.
///
/// Invariant: every compare result between an `Int` and a `Float`, in either
/// position and through a whole value or a field, agrees with the exact
/// order. Witness: Hegel draws edge integers around 2^53 and the i64 limits,
/// and floats at, beside and far from them, NaNs of both signs, infinities
/// and signed zeros, and checks each against an integer-only reference.
#[hegel::test]
fn numbers_compare_by_value(tc: TestCase) {
    let int = draw_int(&tc);
    let float = draw_float(&tc, int);
    let exact = reference::order_exact(int, float);
    let int_value = Value::Int(int);
    let float_value = Value::Float(OrderedF64::new(float));
    for result in RESULTS {
        let cases = [
            (int_value.clone(), Target::Value(float_value.clone()), exact),
            (float_value.clone(), Target::Value(int_value.clone()), exact.reverse()),
            (
                document("n", int_value.clone()),
                Target::Field { path: field("n"), value: float_value.clone() },
                exact,
            ),
            (
                document("n", float_value.clone()),
                Target::Field { path: field("n"), value: int_value.clone() },
                exact.reverse(),
            ),
        ];
        for (stored, target, ordering) in cases {
            let context = format!("{stored:?} {result:?} {target:?}");
            assert_eq!(holds(stored, target, result), Ok(passes(ordering, result)), "{context}");
        }
    }
}

/// What a one-compare transaction must do: take a branch, or be refused.
enum Expect {
    Branch(bool),
    Refused(&'static str, &'static str),
}

fn apply_guarded(store: &Store, compares: Vec<Compare>) -> Result<bool, Conflict> {
    let marker = b"branch".to_vec();
    let version = store.applied() + 1;
    let outcome = store.apply(
        version,
        Txn {
            compares,
            success: vec![Op::Put { key: marker.clone(), value: Value::Bool(true) }],
            failure: vec![Op::Put { key: marker.clone(), value: Value::Bool(false) }],
        },
        Events::Skip,
    )?;
    let written = store.get(&marker, version).unwrap().unwrap().record.value;
    assert_eq!(written, Value::Bool(outcome.succeeded));
    Ok(outcome.succeeded)
}

fn seed(store: &Store) {
    let account = Value::Map(BTreeMap::from([
        ("balance".to_owned(), Value::Int(25)),
        ("name".to_owned(), Value::Str("x".to_owned())),
        ("null".to_owned(), Value::Null),
    ]));
    let put = Op::Put { key: b"a".to_vec(), value: account };
    store.apply(1, Txn { success: vec![put], ..Default::default() }, Events::Skip).unwrap();
}

/// Property: Ordering across types is refused and writes nothing.
///
/// Invariant: equality across kinds is defined and false, null equals only
/// null, ints and floats order by value, and a greater or less compare
/// across any other kinds refuses the transaction with a typed error naming
/// both kinds, leaving the store as it was. Witness: a table of field and
/// whole-value compares applied through `Store::apply`, and a refusal that a
/// false compare before it does not mask.
#[test]
fn ordering_across_types_is_refused() {
    use CompareResult::{Equal, Greater, Less, NotEqual};
    let store = Store::new();
    seed(&store);
    let at = |name: &str, value: Value| Target::Field { path: field(name), value };
    let text = || Value::Str("25".to_owned());
    let float = |value: f64| Value::Float(OrderedF64::new(value));
    let cases = [
        (at("balance", float(10.0)), Greater, Expect::Branch(true)),
        (at("balance", float(25.0)), Equal, Expect::Branch(true)),
        (at("balance", float(25.5)), Less, Expect::Branch(true)),
        (at("balance", text()), Equal, Expect::Branch(false)),
        (at("balance", text()), NotEqual, Expect::Branch(true)),
        (at("balance", Value::Null), Equal, Expect::Branch(false)),
        (at("null", Value::Null), Equal, Expect::Branch(true)),
        (at("null", Value::Null), NotEqual, Expect::Branch(false)),
        (at("null", Value::Int(0)), Equal, Expect::Branch(false)),
        (at("null", Value::Bool(false)), NotEqual, Expect::Branch(true)),
        (at("balance", text()), Greater, Expect::Refused("an int", "a string")),
        (at("name", Value::Int(1)), Less, Expect::Refused("a string", "an int")),
        (at("null", Value::Int(0)), Greater, Expect::Refused("null", "an int")),
        (at("balance", Value::Null), Less, Expect::Refused("an int", "null")),
        (Target::Value(Value::Int(1)), Greater, Expect::Refused("a map", "an int")),
        (Target::Value(Value::Null), Equal, Expect::Branch(false)),
    ];
    for (target, result, expect) in cases {
        let context = format!("{target:?} {result:?}");
        let applied = store.applied();
        let bytes = store.bytes();
        let outcome = apply_guarded(&store, vec![Compare { keys: point(b"a"), target, result }]);
        match expect {
            Expect::Branch(taken) => assert_eq!(outcome, Ok(taken), "{context}"),
            Expect::Refused(stored, target) => {
                assert_eq!(outcome, Err(Conflict::Unordered { stored, target }), "{context}");
                assert_eq!((store.applied(), store.bytes()), (applied, bytes), "{context}");
            }
        }
    }
    let false_first = vec![
        Compare { keys: point(b"a"), target: Target::Version(99), result: Equal },
        Compare { keys: point(b"a"), target: at("name", Value::Int(1)), result: Greater },
    ];
    let refused = Conflict::Unordered { stored: "a string", target: "an int" };
    assert_eq!(apply_guarded(&store, false_first), Err(refused.clone()));
    assert_eq!(refused.to_string(), "A compare cannot order a string against an int.");
}

/// Property: An absent field fails every compare.
///
/// Invariant: a path that selects nothing makes every compare false, even
/// one whose target kind could not be ordered against a present value, and
/// is never refused. Witness: every result against targets of every kind,
/// through a missing key, an index into a map, and a key with no live value.
#[test]
fn absent_field_fails_every_compare() {
    let store = Store::new();
    seed(&store);
    let targets = [
        Value::Null,
        Value::Bool(true),
        Value::Int(0),
        Value::Float(OrderedF64::new(0.0)),
        Value::Str(String::new()),
        Value::Bytes(Vec::new()),
        Value::List(Vec::new()),
        Value::Map(BTreeMap::new()),
    ];
    let absent = [
        (point(b"a"), field("missing")),
        (point(b"a"), vec![PathSeg::Index(0)]),
        (point(b"absent"), field("balance")),
    ];
    for (keys, path) in &absent {
        for value in &targets {
            for result in RESULTS {
                let target = Target::Field { path: path.clone(), value: value.clone() };
                let context = format!("{keys:?} {target:?} {result:?}");
                let compare = Compare { keys: keys.clone(), target, result };
                assert_eq!(apply_guarded(&store, vec![compare]), Ok(false), "{context}");
            }
        }
    }
}

/// Invariant: floats compare as numbers among themselves, so equality stays
/// transitive across ints and floats: -0 equals +0, as both equal Int 0.
/// Witness: every pair of edge floats, signed zeros and NaNs included,
/// against IEEE order with NaNs placed by the total order.
#[test]
fn floats_compare_as_numbers() {
    let edges = [-f64::NAN, f64::NEG_INFINITY, -1.5, -0.0, 0.0, 1.5, f64::INFINITY, f64::NAN];
    for a in edges {
        for b in edges {
            let ordering = a.partial_cmp(&b).unwrap_or_else(|| a.total_cmp(&b));
            for result in RESULTS {
                let stored = Value::Float(OrderedF64::new(a));
                let target = Target::Value(Value::Float(OrderedF64::new(b)));
                let context = format!("{a} {result:?} {b}");
                assert_eq!(
                    holds(stored, target, result),
                    Ok(passes(ordering, result)),
                    "{context}"
                );
            }
        }
    }
    let zero = |x: f64| Value::Float(OrderedF64::new(x));
    assert_eq!(holds(zero(-0.0), Target::Value(Value::Int(0)), CompareResult::Equal), Ok(true));
    assert_eq!(holds(zero(0.0), Target::Value(Value::Int(0)), CompareResult::Equal), Ok(true));
}
