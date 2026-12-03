//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Exercise a committed descriptor change against a stale route.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::http::{HeaderMap, HeaderValue};
use basisdb_proto::generated::basisdb::kv::v1::{RangeMismatch, TxnRequest};
use connectrpc::ErrorCode;

use super::versioned::{put, range};
use super::{test_config, wait_for_runtime_leader};
use crate::directory::RouteHint;
use crate::range::{RangeId, Ranges};
use crate::service::KvApi;

fn hint(value: &'static str) -> Option<RouteHint> {
    let mut headers = HeaderMap::new();
    headers.insert("basisdb-range", HeaderValue::from_static(value));
    RouteHint::parse(&headers).unwrap()
}

pub(super) async fn wait_for_generation(ranges: &Ranges, generation: u64) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while ranges.generation(ranges.first()) != generation {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for the committed descriptor")
}

#[tokio::test]
async fn stale_route_is_refused_before_apply_and_committed_generation_survives_reopen() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let mut config = test_config(dir.path());
    config.split_keys = vec![b"m".to_vec()];
    let ranges = Arc::new(Ranges::open(&config).await?);
    let api = KvApi::new(ranges.clone());
    let driver = tokio::spawn({
        let ranges = ranges.clone();
        async move {
            futures_util::future::try_join_all(ranges.all().map(|r| r.runtime.clone().run())).await
        }
    });
    let catalog = tokio::spawn({
        let ranges = ranges.clone();
        async move { crate::meta::run(&ranges).await }
    });
    wait_for_generation(&ranges, 1).await?;
    wait_for_runtime_leader(&ranges.first().runtime).await?;
    assert_eq!(ranges.select(0)?.id.0, 1);
    assert_eq!(crate::meta::bump_generation(&ranges, RangeId(1), 1).await?, 2);
    let lost = crate::meta::bump_generation(&ranges, RangeId(1), 1).await.unwrap_err();
    assert_eq!(lost.code, ErrorCode::Aborted);
    wait_for_generation(&ranges, 2).await?;

    let request = TxnRequest { success: vec![put(b"a", b"value")], ..Default::default() };
    let refused = api.txn_routed(request.clone(), hint("1/1")).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::FailedPrecondition);
    assert_eq!(refused.message.as_deref(), Some("range_mismatch"));
    let detail = refused
        .details
        .iter()
        .find_map(|detail| detail.debug.clone())
        .context("mismatch detail")?;
    let mismatch: RangeMismatch = serde_json::from_value(detail)?;
    assert_eq!(mismatch.current.range_id, 1);
    assert_eq!(mismatch.current.end_key, b"m");
    assert_eq!(mismatch.current.generation, 2);
    assert_eq!(api.range_at(range(b"a", b"", 0)).await?.kvs.len(), 0);
    assert!(api.txn_routed(request, hint("1/2")).await?.succeeded);
    assert_eq!(api.range_at(range(b"a", b"", 0)).await?.kvs[0].value, b"value");

    catalog.abort();
    let _ = catalog.await;
    for range in ranges.all() {
        range.runtime.stop();
    }
    driver.await??;
    ranges.shutdown(&config).await?;
    drop(api);
    drop(ranges);

    let reopened = Arc::new(Ranges::open(&config).await?);
    let driver = tokio::spawn({
        let ranges = reopened.clone();
        async move {
            futures_util::future::try_join_all(ranges.all().map(|r| r.runtime.clone().run())).await
        }
    });
    let catalog = tokio::spawn({
        let ranges = reopened.clone();
        async move { crate::meta::run(&ranges).await }
    });
    wait_for_generation(&reopened, 2).await?;
    catalog.abort();
    let _ = catalog.await;
    for range in reopened.all() {
        range.runtime.stop();
    }
    driver.await??;
    reopened.shutdown(&config).await?;
    Ok(())
}

#[tokio::test]
async fn committed_source_fence_survives_memory_and_sorted_run_snapshots() -> Result<()> {
    for sorted_runs in [false, true] {
        let dir = tempfile::tempdir()?;
        let mut config = test_config(&dir.path().join("node"));
        config.run_store_dir = sorted_runs.then(|| dir.path().join("runs"));
        config.snapshot_entries = 1;
        let (ranges, runtime, state) = Ranges::open_first(&config).await?;
        let api = KvApi::new(ranges.clone());
        let driver = tokio::spawn(runtime.clone().run());
        wait_for_runtime_leader(&runtime).await?;

        let before = TxnRequest { success: vec![put(b"a", b"before")], ..Default::default() };
        assert!(api.txn_apply(before).await?.succeeded);
        let result =
            runtime.propose(crate::command::KvCommand::FenceWrites { generation: 1 }).await?;
        let crate::command::KvApplyResult::WritesFenced { index: fence_index } = result else {
            anyhow::bail!("expected a committed fence");
        };
        assert_eq!(state.read().await.applied, fence_index);
        let replay =
            runtime.propose(crate::command::KvCommand::FenceWrites { generation: 1 }).await?;
        assert!(
            matches!(replay, crate::command::KvApplyResult::WritesFenced { index } if index == fence_index)
        );
        let conflicting =
            runtime.propose(crate::command::KvCommand::FenceWrites { generation: 2 }).await;
        assert!(matches!(conflicting, Err(error) if error.code == ErrorCode::Aborted));
        let after = TxnRequest { success: vec![put(b"a", b"after")], ..Default::default() };
        let refused = api.txn_apply(after.clone()).await.unwrap_err();
        assert_eq!(refused.message.as_deref(), Some("range writes are fenced"));

        let snapshot_dir = config.for_range(RangeId(1)).snapshot_dir();
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if crate::snapshot::read(&snapshot_dir)?
                    .is_some_and(|(meta, _)| meta.index >= fence_index)
                {
                    return Ok::<(), crate::snapshot::SnapshotError>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        runtime.stop();
        driver.await??;
        ranges.shutdown(&config).await?;
        drop(state);
        drop(api);
        drop(runtime);
        drop(ranges);

        let (ranges, runtime, state) = Ranges::open_first(&config).await?;
        let restored = state.read().await.write_fence.context("snapshot lost the fence")?;
        assert_eq!(restored.generation.get(), 1);
        assert_eq!(restored.index, fence_index);
        let api = KvApi::new(ranges.clone());
        let driver = tokio::spawn(runtime.clone().run());
        wait_for_runtime_leader(&runtime).await?;
        let refused = api.txn_apply(after).await.unwrap_err();
        assert_eq!(refused.message.as_deref(), Some("range writes are fenced"));
        assert_eq!(api.range_at(range(b"a", b"", 0)).await?.kvs[0].value, b"before");
        runtime.stop();
        driver.await??;
        ranges.shutdown(&config).await?;
    }
    Ok(())
}
