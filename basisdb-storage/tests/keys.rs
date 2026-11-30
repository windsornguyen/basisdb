//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Invariant: stored keys sort as (user key ascending, revision descending,
//! kind ascending), and decode back to the key, revision and kind they
//! encode (`spec/14-storage.md`, Keys).
//!
//! Witness: Hegel draws keys over the bytes 0x00, 0x01, 0xFF and `a`, so
//! keys are often prefixes of each other and hold the bytes escaping
//! rewrites, and revisions at the boundaries of the revision format:
//! logical 2,047, its carry into the next microsecond, 0 and 2^63 - 1. A
//! seek for a read at `s` must land at or before exactly the versions at or
//! below `s`.

#![allow(clippy::needless_pass_by_value, clippy::expect_used)]

use std::cmp::Reverse;

use basisdb_storage::key::{self, Kind};
use hegel::TestCase;
use hegel::generators as gs;

const ALPHABET: [u8; 4] = [0x00, 0x01, 0xFF, b'a'];
const KINDS: [Kind; 4] = [Kind::Intent, Kind::Value, Kind::Tombstone, Kind::Delta];

fn user_key(tc: &TestCase) -> Vec<u8> {
    let len = tc.draw(gs::integers::<usize>().min_value(0).max_value(5));
    (0..len).map(|_| ALPHABET[tc.draw(gs::integers::<usize>().min_value(0).max_value(3))]).collect()
}

fn revision(tc: &TestCase) -> u64 {
    let micros = tc.draw(gs::integers::<u64>().min_value(0).max_value((1 << 52) - 1));
    match tc.draw(gs::integers::<u8>().min_value(0).max_value(5)) {
        0 => micros << 11 | 2047,
        1 => (micros << 11 | 2047) + 1,
        2 => 0,
        3 => (1 << 63) - 1,
        _ => micros << 11 | tc.draw(gs::integers::<u64>().min_value(0).max_value(2047)),
    }
}

fn kind(tc: &TestCase) -> Kind {
    KINDS[tc.draw(gs::integers::<usize>().min_value(0).max_value(3))]
}

#[hegel::test]
fn stored_keys_sort_and_round_trip(tc: TestCase) {
    let (a, b) =
        ((user_key(&tc), revision(&tc), kind(&tc)), (user_key(&tc), revision(&tc), kind(&tc)));
    let (stored_a, stored_b) = (key::encode(&a.0, a.1, a.2), key::encode(&b.0, b.1, b.2));
    let expected = (&a.0, Reverse(a.1), a.2 as u8).cmp(&(&b.0, Reverse(b.1), b.2 as u8));
    assert_eq!(stored_a.cmp(&stored_b), expected, "order of {a:?} and {b:?}");
    let decoded = key::decode(&stored_a).expect("an encoded key decodes");
    assert_eq!(key::unescape(decoded.prefix).as_ref(), Ok(&a.0), "user key of {a:?}");
    assert_eq!((decoded.revision, decoded.kind), (a.1, a.2), "suffix of {a:?}");
    let at = revision(&tc);
    let seek = key::seek(&a.0, at);
    assert_eq!(seek <= stored_a, a.1 <= at, "seek for {:?} at {at} against {a:?}", a.0);
    assert!(seek.starts_with(&key::escape(&a.0)), "a seek stays within its key");
}
