//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The documents the differential tests run on.
//!
//! By default they are generated: Bluesky-shaped events with the hazards a
//! shredder must survive, so the tests run anywhere. Setting
//! `BASISDB_JSONBENCH_NDJSON` to a gzipped `JSONBench` file runs them on its
//! first `CORPUS_LINES` lines instead.

use std::io::{BufRead, BufReader};

use flate2::read::MultiGzDecoder;

pub(crate) const CORPUS_LINES: usize = 100_000;

const DIDS: u64 = 3_000;
const COLLECTIONS: [&str; 8] = [
    "app.bsky.feed.like",
    "app.bsky.feed.like",
    "app.bsky.feed.like",
    "app.bsky.graph.follow",
    "app.bsky.feed.post",
    "app.bsky.feed.repost",
    "app.bsky.graph.block",
    "app.bsky.actor.profile",
];
const OPERATIONS: [&str; 4] = ["create", "create", "update", "delete"];
const KINDS: [&str; 5] = ["commit", "commit", "commit", "identity", "account"];
const TEXTS: [&str; 5] = ["héllo", "wörld 🌍", "tab\there", "line\nbreak", "back\\slash"];
const START_MICROS: u64 = 1_732_206_349_000_000;

/// The corpus lines: the file named by `BASISDB_JSONBENCH_NDJSON`, or
/// generated ones.
pub(crate) fn corpus() -> Vec<String> {
    match std::env::var_os("BASISDB_JSONBENCH_NDJSON") {
        Some(path) => {
            let file = fs_err::File::open(path).expect("BASISDB_JSONBENCH_NDJSON names a file");
            BufReader::new(MultiGzDecoder::new(file))
                .lines()
                .take(CORPUS_LINES)
                .collect::<Result<_, _>>()
                .expect("BASISDB_JSONBENCH_NDJSON is gzipped NDJSON")
        }
        None => generate(CORPUS_LINES),
    }
}

/// A xorshift generator, so the corpus is the same on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[usize::try_from(self.below(items.len() as u64)).expect("small index")]
    }
}

/// Events with the `JSONBench` paths, plus mixed types at one path, arrays,
/// nulls, empty objects, odd keys, floats, large integers, unicode and
/// `time_us` sometimes written as a string.
fn generate(lines: usize) -> Vec<String> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    (0..lines as u64)
        .map(|index| {
            let did = format!("did:plc:{:06}", rng.below(DIDS));
            let micros = START_MICROS + index * 3_700 + rng.below(1_000_000_000);
            let time_us = if rng.below(50) == 0 {
                serde_json::json!(micros.to_string())
            } else {
                serde_json::json!(micros)
            };
            let kind = rng.pick(&KINDS);
            let mut event = serde_json::json!({ "did": did, "time_us": time_us, "kind": kind });
            if kind == "commit" && rng.below(100) != 0 {
                event["commit"] = serde_json::json!({
                    "rev": format!("3lb{:x}", rng.next() & 0xffff),
                    "operation": rng.pick(&OPERATIONS),
                    "collection": rng.pick(&COLLECTIONS),
                    "record": record(&mut rng),
                });
            } else {
                event[kind] =
                    serde_json::json!({ "seq": rng.below(1 << 40), "active": rng.below(2) == 0 });
            }
            event.to_string()
        })
        .collect()
}

fn record(rng: &mut Rng) -> serde_json::Value {
    let value = match rng.below(6) {
        0 => serde_json::json!(rng.below(1000)),
        1 => serde_json::json!(f64::from(u32::try_from(rng.below(1000)).expect("small")) / 8.0),
        2 => serde_json::json!(format!("v{}", rng.below(100))),
        3 => serde_json::json!(rng.below(2) == 0),
        4 => serde_json::Value::Null,
        _ => serde_json::json!(u64::MAX - rng.below(10)),
    };
    let text = rng.pick(&TEXTS);
    serde_json::json!({
        "text": text,
        "langs": if rng.below(3) == 0 { serde_json::json!(["en", {"x": 1}]) } else { serde_json::json!([]) },
        "value": value,
        "empty": {},
        "": rng.below(3),
        "a.b": { "c": rng.below(2) == 0 },
    })
}
