//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Retention changes, log-clock changes and durable reopen match a timestamp model.

use std::collections::BTreeSet;
use std::sync::Arc;

use basisdb_mvcc::{Events, Op, Txn, Value};
use basisdb_storage::{Engine, EngineOptions};
use hegel::TestCase;
use hegel::generators as gs;
use object_store::memory::InMemory;

use crate::command::{KvCommand, KvEntry, KvState};

fn key(timestamp: u64) -> Vec<u8> {
    [b"log/".as_slice(), &timestamp.to_be_bytes()].concat()
}

#[hegel::test]
fn retention_matches_time_model_across_policy_changes_and_reopen(tc: TestCase) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let objects = Arc::new(InMemory::new());
        let mut engine = Engine::open(objects.clone(), "replica".into(), EngineOptions::default())
            .await
            .unwrap();
        let mut state = KvState::new();
        let mut expected = BTreeSet::new();
        let mut clock = 0;
        for revision in 1..=100 {
            let at_ms = tc.draw(gs::integers::<u64>().min_value(0).max_value(500));
            match tc.draw(gs::integers::<u8>().min_value(0).max_value(3)) {
                0 | 1 => {
                    let timestamp = tc.draw(gs::integers::<u64>().min_value(0).max_value(31)) * 20;
                    let txn = Txn {
                        success: vec![Op::Put {
                            key: key(timestamp),
                            value: Value::Bytes(vec![42]),
                        }],
                        ..Txn::default()
                    };
                    engine.apply(revision, txn, Events::Skip).await.unwrap();
                    expected.insert(timestamp);
                    state.clock_ms = state.clock_ms.max(at_ms);
                    state.applied = revision;
                    clock = clock.max(at_ms);
                }
                2 => {
                    let retain_ms = tc.draw(gs::integers::<u64>().min_value(1).max_value(600));
                    let command = KvCommand::ExpirePrefix {
                        prefix: b"log/".to_vec(),
                        start: b"log/".to_vec(),
                        end: Some(b"log0".to_vec()),
                        retain_ms,
                    };
                    state
                        .apply_command(revision, KvEntry { at_ms, command }, Some(&mut engine))
                        .await
                        .unwrap();
                    clock = clock.max(at_ms);
                    if let Some(cutoff) = clock.checked_sub(retain_ms) {
                        expected.retain(|timestamp| *timestamp >= cutoff);
                    }
                }
                _ => {
                    engine.flush(engine.reader().applied()).await.unwrap();
                    let saved = postcard::to_stdvec(&state).unwrap();
                    drop(engine);
                    engine =
                        Engine::open(objects.clone(), "replica".into(), EngineOptions::default())
                            .await
                            .unwrap();
                    state = postcard::from_bytes(&saved).unwrap();
                    assert_eq!(state.clock_ms, clock);
                }
            }
            for timestamp in (0..32).map(|value| value * 20) {
                let actual = engine.reader().get(&key(timestamp), engine.reader().applied()).await;
                assert_eq!(actual.unwrap().is_some(), expected.contains(&timestamp));
            }
        }
    });
}
