//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Automatic prefix expiry and durable run reclamation.

use std::time::Duration;

use anyhow::{Result, bail};
use basisdb_mvcc::{Op, Txn, Value};
use basisdb_proto::generated::basisdb::kv::v1::{WatchRequest, event::EventType};
use basisdb_storage::Snapshot;
use futures_util::StreamExt;

use super::cluster::Cluster;
use super::{WAIT_LIMIT, test_config, until, wait_for_runtime_leader};
use crate::command::{KvApplyResult, KvCommand};
use crate::config::RetentionPolicy;
use crate::range::Ranges;
use crate::runtime::RaftRuntime;
use crate::service::KvApi;
use crate::txn::{Report, TxnCommand};

const DAY: u64 = 86_400_000;

async fn put(runtime: &RaftRuntime, key: &[u8]) -> Result<u64> {
    put_keys(runtime, &[key.to_vec()]).await
}

async fn put_keys(runtime: &RaftRuntime, keys: &[Vec<u8>]) -> Result<u64> {
    let puts = keys
        .iter()
        .map(|key| Op::Put { key: key.clone(), value: Value::Bytes(vec![42; 4096]) })
        .collect();
    let txn = TxnCommand {
        txn: Txn { success: puts, ..Txn::default() },
        success: vec![Report::default(); keys.len()],
        failure: Vec::new(),
    };
    let KvApplyResult::Txn(response) =
        runtime.propose(KvCommand::Txn { client_id: 0, sequence: 0, txn }).await?
    else {
        bail!("unexpected transaction response");
    };
    assert!(response.succeeded);
    Ok(response.revision)
}

async fn wait_for_checkpoint(runtime: &RaftRuntime, through: u64) -> Result<()> {
    let path = crate::snapshot::current_path(&runtime.config().snapshot_dir());
    tokio::time::timeout(WAIT_LIMIT, async {
        while !crate::snapshot::read_meta(&path, None).is_ok_and(|meta| meta.index >= through) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

fn bytes(dir: &std::path::Path) -> Result<u64> {
    let mut total = 0;
    for entry in fs_err::read_dir(dir)? {
        total += entry?.metadata()?.len();
    }
    Ok(total)
}

/// The scheduler expires only the old week boundary's predecessors,
/// delivers one delete per key, and covered runs leave both stores.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expire_a_prefix_automatically_and_reclaim_its_runs() -> Result<()> {
    expire_prefix(false).await
}

/// Mixed-age runs rewrite only the surviving keys and recover after reclamation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reclaim_a_run_that_straddles_the_retention_boundary() -> Result<()> {
    expire_prefix(true).await
}

#[expect(clippy::disallowed_types, reason = "the fixture chooses ages relative to the Raft clock")]
async fn expire_prefix(mixed: bool) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let runs = temp.path().join("runs");
    let mut config = test_config(&temp.path().join("node"));
    config.run_store_dir = Some(runs.clone());
    config.snapshot_entries = 1;
    let now = u64::try_from(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis(),
    )?;
    let keys: Vec<_> = (0..30)
        .map(|day| [b"log/".as_slice(), &(now - (29 - day) * DAY).to_be_bytes()].concat())
        .collect();
    let (_, runtime, _) = Ranges::open_first(&config).await?;
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;
    if mixed {
        wait_for_checkpoint(&runtime, put_keys(&runtime, &keys).await?).await?;
    } else {
        for key in &keys {
            wait_for_checkpoint(&runtime, put(&runtime, key).await?).await?;
        }
    }
    let replica =
        runs.join("ranges/1/replicas").join(runtime.member().node().0.to_string()).join("runs");
    let before = bytes(&replica)?;
    let original: Vec<_> = fs_err::read_dir(&replica)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()?;
    runtime.stop();
    driver.await??;
    drop(runtime);

    config.retention =
        vec![RetentionPolicy { prefix: b"log/".to_vec(), retain_ms: 7 * DAY, period_ms: 20 }];
    let (ranges, runtime, state) = Ranges::open_first(&config).await?;
    let api = KvApi::new(ranges);
    let mut watch = api
        .watch_from(WatchRequest {
            key: b"log/".to_vec(),
            range_end: b"log0".to_vec(),
            ..WatchRequest::default()
        })
        .await?;
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;
    let response = tokio::time::timeout(WAIT_LIMIT, watch.next())
        .await?
        .ok_or_else(|| anyhow::anyhow!("watch closed before expiry"))??;
    let deleted: Vec<_> = response.events.iter().map(|event| event.kv.key.as_slice()).collect();
    assert!(response.events.iter().all(|event| event.r#type == EventType::EVENT_TYPE_DELETE));
    assert_eq!(deleted, keys[..23].iter().map(Vec::as_slice).collect::<Vec<_>>());
    drop(watch);

    let result = runtime.propose(KvCommand::Compact { below: response.revision }).await?;
    assert!(
        matches!(result, KvApplyResult::Compact(compact) if compact.revision == response.revision)
    );
    let applied = state.read().await.applied;
    wait_for_checkpoint(&runtime, applied).await?;
    let after = bytes(&replica)?;
    assert!(after * 4 < before, "private bytes: {before} -> {after}");
    assert_eq!(
        original.iter().filter(|path| path.exists()).count(),
        if mixed { 0 } else { 7 },
        "daily runs inside the window must survive without being rewritten",
    );
    let shared = runs.join("ranges/1/shared/runs");
    tokio::time::timeout(WAIT_LIMIT, async {
        while !bytes(&shared).is_ok_and(|after| after * 4 < before) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let shared_after = bytes(&shared)?;
    assert!(shared_after * 4 < before, "shared bytes: {before} -> {shared_after}");

    runtime.stop();
    driver.await??;
    drop(api);
    drop(runtime);
    drop(state);
    let (_, runtime, state) = Ranges::open_first(&config).await?;
    let store = state.read().await.read_store();
    let pin = store.pin(store.applied())?;
    for (index, key) in keys.iter().enumerate() {
        let value = pin.get(key).await?.map(|kv| kv.record.value);
        assert_eq!(value, (index >= 23).then(|| Value::Bytes(vec![42; 4096])));
    }
    drop(runtime);
    Ok(())
}

/// A replacement leader applies retention to a late-arriving old key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn continue_prefix_expiry_after_leader_loss() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let policy = RetentionPolicy { prefix: b"log/".to_vec(), retain_ms: DAY, period_ms: 20 };
    let cluster = Cluster::start_retaining(dir.path(), &[policy]).await?;
    let group = cluster.group(&[0, 1, 2]);
    let leader = group.leader().await?;
    let future = [b"log/".as_slice(), &u64::MAX.to_be_bytes()].concat();
    let revision = put(group.runtime(leader), &future).await?;
    let others: Vec<_> = (0..3).filter(|node| *node != leader).collect();
    let survivors = cluster.group(&others);
    let runtimes: Vec<_> = others.iter().map(|&node| survivors.runtime(node)).collect();
    until(&runtimes, || async {
        for &node in &others {
            if cluster.states[node].read().await.applied < revision {
                return Ok(false);
            }
        }
        Ok(true)
    })
    .await?;
    cluster.kill(leader);
    let replacement = survivors.leader().await?;
    let old = [b"log/".as_slice(), &0_u64.to_be_bytes()].concat();
    let revision = put(survivors.runtime(replacement), &old).await?;
    until(&runtimes, || async {
        for &node in &others {
            let store = cluster.states[node].read().await.read_store();
            if store.applied() <= revision {
                return Ok(false);
            }
            let pin = store.pin(store.applied())?;
            if pin.get(&old).await?.is_some() {
                return Ok(false);
            }
            assert_eq!(pin.get(&future).await?.unwrap().record.value, Value::Bytes(vec![42; 4096]));
        }
        Ok(true)
    })
    .await?;
    Ok(())
}
