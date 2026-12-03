//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Property tests for per-table locking and cancellation safety in `SegmentCache`.

#![allow(clippy::needless_pass_by_value)]

use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use hegel::TestCase;
use hegel::generators as gs;
use tokio::sync::{Notify, RwLock};
use tokio::time::timeout;

use crate::command::{KvCommand, KvEntry, KvState};
use crate::tables::SegmentCache;

const TIMEOUT: Duration = Duration::from_secs(5);

async fn state_with_table(table: &str, rows: usize) -> Arc<RwLock<KvState>> {
    let mut state = KvState::new();
    let _ = state.apply(1, KvEntry { at_ms: 0, command: KvCommand::RegisterSession }).await;
    let lines: Vec<String> = (0..rows).map(|i| format!("{{\"n\":{i}}}")).collect();
    state
        .apply(
            2,
            KvEntry {
                at_ms: 0,
                command: KvCommand::Ingest {
                    client_id: 1,
                    sequence: 1,
                    table: table.to_owned(),
                    lines,
                },
            },
        )
        .await
        .expect("ingest succeeds");
    Arc::new(RwLock::new(state))
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "the test holds table_a's state lock to stall its scan"
)]
async fn scan_unrelated_while_first_stalls(rows_a: usize, rows_b: usize) {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Arc::new(SegmentCache::new(dir.path().to_path_buf()));
    let state_a = state_with_table("table_a", rows_a).await;
    let state_b = state_with_table("table_b", rows_b).await;

    // Hold state_a's write guard so scanning table_a pauses inside rows_from.
    let guard_a = state_a.write().await;
    let started = Arc::new(Notify::new());
    let scan_a = tokio::spawn({
        let cache = cache.clone();
        let state_a = state_a.clone();
        let started = started.clone();
        async move {
            started.notify_one();
            cache.scan("table_a", &state_a).await
        }
    });
    started.notified().await;
    // On a current-thread runtime one yield drives scan_a to its first pending await.
    tokio::task::yield_now().await;

    let segments_b = timeout(TIMEOUT, cache.scan("table_b", &state_b))
        .await
        .expect("scan on unrelated table must not wait behind table_a")
        .expect("table_b scan succeeds");
    let total_b: usize = segments_b.iter().map(basisdb_columnar::segment::Segment::rows).sum();
    assert_eq!(total_b, rows_b);

    drop(guard_a);
    let segments_a = timeout(TIMEOUT, scan_a)
        .await
        .expect("table_a finishes after guard release")
        .expect("join")
        .expect("table_a scan succeeds");
    let total_a: usize = segments_a.iter().map(basisdb_columnar::segment::Segment::rows).sum();
    assert_eq!(total_a, rows_a);
}

/// Invariant: `SegmentCache::scan` serializes each table under its own lock, so a blocked
/// scan on one table never blocks concurrent scans on unrelated tables. Witness: Hegel
/// draws row counts for two tables, holds table A's state write lock while starting a scan
/// of table A, verifies a scan of table B completes immediately, then releases the write
/// lock and checks table A's row count.
#[hegel::test(test_cases = 15)]
fn segment_cache_scans_unrelated_tables_independently(tc: TestCase) {
    let rows_a = tc.draw(gs::integers::<usize>().min_value(1).max_value(64));
    let rows_b = tc.draw(gs::integers::<usize>().min_value(1).max_value(64));
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(scan_unrelated_while_first_stalls(rows_a, rows_b));
}

/// Invariant: concurrent and cancelled `SegmentCache::scan` calls across multiple tables
/// never leave a corrupted catalog or lose rows. Witness: Hegel draws table counts, row
/// counts, and cancellation patterns, cancels futures after starting their blocking work,
/// and verifies exact row counts from both the live cache and a fresh cache opened from
/// disk.
#[hegel::test(test_cases = 15)]
fn segment_cache_survives_concurrent_and_cancelled_scans(tc: TestCase) {
    let table_count = tc.draw(gs::integers::<usize>().min_value(1).max_value(4));
    let scans = tc.draw(gs::integers::<usize>().min_value(3).max_value(10));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = KvState::new();
        let _ = state.apply(1, KvEntry { at_ms: 0, command: KvCommand::RegisterSession }).await;
        let mut expected_rows = Vec::with_capacity(table_count);
        for t in 0..table_count {
            let rows = tc.draw(gs::integers::<usize>().min_value(1).max_value(64));
            let lines: Vec<String> = (0..rows).map(|i| format!("{{\"n\":{i}}}")).collect();
            let table = format!("t_{t}");
            state
                .apply(
                    u64::try_from(t + 2).expect("u64"),
                    KvEntry {
                        at_ms: 0,
                        command: KvCommand::Ingest {
                            client_id: 1,
                            sequence: u64::try_from(t + 1).expect("u64"),
                            table,
                            lines,
                        },
                    },
                )
                .await
                .expect("ingest");
            expected_rows.push(rows);
        }
        let state = Arc::new(RwLock::new(state));
        let cache = Arc::new(SegmentCache::new(dir.path().to_path_buf()));

        let mut handles = Vec::new();
        for s in 0..scans {
            let t = tc.draw(gs::integers::<usize>().min_value(0).max_value(table_count - 1));
            let cancel = tc.draw(gs::booleans());
            let table = format!("t_{t}");
            if cancel && s + 1 < scans {
                // Poll once to spawn the blocking extend task, then drop the awaiting future.
                let _ = cache.scan(&table, &state).now_or_never();
            } else {
                let cache = cache.clone();
                let state = state.clone();
                handles.push((t, tokio::spawn(async move { cache.scan(&table, &state).await })));
            }
        }
        for (t, h) in handles {
            let segments = timeout(TIMEOUT, h)
                .await
                .expect("scan completes")
                .expect("join")
                .expect("scan succeeds");
            let total: usize = segments.iter().map(basisdb_columnar::segment::Segment::rows).sum();
            assert_eq!(total, expected_rows[t], "table t_{t} row count mismatch");
        }
        let fresh = SegmentCache::new(dir.path().to_path_buf());
        for (t, expected) in expected_rows.iter().enumerate() {
            let segments = fresh.scan(&format!("t_{t}"), &state).await.expect("reopen scan");
            let total: usize = segments.iter().map(basisdb_columnar::segment::Segment::rows).sum();
            assert_eq!(total, *expected);
        }
    });
}

#[tokio::test]
async fn encrypted_table_cache_reopens_sealed_segments() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let key = basisdb_crypto::ClusterKey::from_bytes(&[7; 32])?;
    let rows = crate::tables::SEAL_ROWS + 1;
    let state = state_with_table("documents", rows).await;
    for _ in 0..2 {
        let cache = SegmentCache::encrypted(dir.path().to_path_buf(), Some(key.clone()));
        let segments = cache.scan("documents", &state).await?;
        assert_eq!(
            segments.iter().map(basisdb_columnar::segment::Segment::rows).sum::<usize>(),
            rows
        );
    }
    for entry in fs_err::read_dir(dir.path().join("documents"))? {
        let bytes = fs_err::read(entry?.path())?;
        assert!(bytes.starts_with(b"BDBCRYPT"));
    }
    let no_key = SegmentCache::new(dir.path().to_path_buf());
    assert!(no_key.scan("documents", &state).await.is_err());
    let wrong = basisdb_crypto::ClusterKey::from_bytes(&[8; 32])?;
    let cache = SegmentCache::encrypted(dir.path().to_path_buf(), Some(wrong));
    assert!(cache.scan("documents", &state).await.is_err());
    Ok(())
}
