//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Data directories that earlier releases wrote with one Raft WAL per range,
//! and a range asked for a fresh base on a running node.

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};
use basisdb_wal::{RecordKind, Wal, WalOptions};
use dedalus_raft::raft::Persistent;
use fs_err as fs;

use super::node_wal::{History, history, same};
use super::{put_command, registered_session, test_config, wait_for_runtime_leader};
use crate::node_wal::NodeWal;
use crate::range::{RangeId, Ranges};
use crate::store::Record;
use crate::v1::KvName;

const LEGACY_DELTA: u16 = 1;
const LEGACY_BASE: u16 = 2;
const NODE_BASE: u16 = 4;

/// Write `history` as an earlier release's per-range WAL in `dir`.
fn write_legacy(dir: &Path, history: &History) -> Result<()> {
    let mut wal = Wal::open(dir, WalOptions::default())?;
    for record in &history.records {
        let (kind, payload) = match record {
            Record::Delta(delta) => (LEGACY_DELTA, serde_json::to_vec(delta)?),
            Record::Base(base) => (LEGACY_BASE, serde_json::to_vec(base.as_ref())?),
        };
        wal.append(RecordKind::new(kind)?, payload)?;
    }
    wal.sync()?;
    Ok(())
}

/// Invariant: a data directory whose ranges kept their own Raft WALs opens with
/// every range's state intact in the node WAL, and keeps no per-range WAL.
/// Witness: range 1 has a plain per-range WAL, range 2 only the `raft.next` and
/// `raft.old` a crash midway through its base swap left, and a crashed
/// conversion left `wal.converting`. After the node opens, the node WAL holds
/// each range's last state and none of those directories remain; a per-range
/// WAL that reappears beside the committed node WAL is deleted unread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_per_range_wals_convert_into_the_node_wal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut config = test_config(dir.path());
    config.split_keys = vec![b"m".to_vec()];
    let ranges = [RangeId(1), RangeId(2)];
    let histories = [history(1, 9)?, history(2, 11)?];
    let raft = |range: RangeId| config.for_range(range).raft_dir();
    write_legacy(&raft(ranges[0]), &histories[0])?;
    write_legacy(&raft(ranges[1]).with_extension("next"), &histories[1])?;
    fs::create_dir_all(raft(ranges[1]).with_extension("old"))?;
    fs::create_dir_all(config.wal_dir().with_extension("converting"))?;

    drop(Ranges::open(&config).await?);
    for leftover in [
        raft(ranges[0]),
        raft(ranges[1]),
        raft(ranges[1]).with_extension("next"),
        raft(ranges[1]).with_extension("old"),
        config.wal_dir().with_extension("converting"),
    ] {
        assert!(!leftover.exists(), "{} survived the conversion", leftover.display());
    }
    let initial = ranges.iter().map(|range| (*range, Persistent::default())).collect();
    let (wal, states) = NodeWal::open(&config.wal_dir(), WalOptions::default(), initial)?;
    drop(wal);
    for (range, history) in ranges.iter().zip(&histories) {
        let last = history.states.last().ok_or_else(|| anyhow::anyhow!("empty history"))?;
        assert!(same(&states[range], last)?, "range {range} lost its state");
    }

    write_legacy(&raft(ranges[0]), &histories[1])?;
    drop(Ranges::open(&config).await?);
    assert!(!raft(ranges[0]).exists(), "a per-range WAL survived beside the node WAL");
    let initial = ranges.iter().map(|range| (*range, Persistent::default())).collect();
    let (_, reopened) = NodeWal::open(&config.wal_dir(), WalOptions::default(), initial)?;
    for range in &ranges {
        assert!(same(&reopened[range], &states[range])?, "range {range} read the stale WAL");
    }
    Ok(())
}

/// The state of the last base `range` wrote into the node WAL at `dir`.
fn last_base(dir: &Path, range: RangeId) -> Result<Option<Persistent>> {
    let wal = Wal::open(dir, WalOptions::default())?;
    let mut last = None;
    for stored in wal.records()? {
        let stored = stored?;
        let Some((prefix, body)) = stored.record.payload.split_first_chunk::<8>() else {
            bail!("record at {:?} names no range", stored.lsn);
        };
        if *prefix == range.0.to_le_bytes() && stored.record.kind.get() == NODE_BASE {
            last = Some(serde_json::from_slice(body)?);
        }
    }
    Ok(last)
}

/// Invariant: a range the WAL asks for a fresh base writes one at its next
/// step, and its state recovers from that base.
/// Witness: on a one-node, two-range node, range 2 commits a key, never
/// compacts, and is asked for a base. After a clean stop the node WAL holds a
/// base for range 2 whose log reaches the key's entry, and a reopened node
/// still serves the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invariant_asked_range_writes_a_fresh_base() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut config = test_config(dir.path());
    config.split_keys = vec![b"m".to_vec()];
    let ranges = Ranges::open(&config).await?;
    let Some(range) = ranges.get(RangeId(2)) else { bail!("range 2 is missing") };
    let runtime = range.runtime.clone();
    let driver = tokio::spawn(runtime.clone().run());
    wait_for_runtime_leader(&runtime).await?;
    let client_id = registered_session(&runtime).await?;
    runtime.propose(put_command(client_id, 1, false)).await?;
    let committed = runtime.progress().await.commit;
    runtime.wal().ask_rebase();
    for _ in 0..200 {
        if !runtime.wal().rebase_asked() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!runtime.wal().rebase_asked(), "range 2 never took the request");
    driver.abort();
    let _ = driver.await;
    ranges.shutdown(&config).await?;
    drop((runtime, ranges));
    let base = last_base(&config.wal_dir(), RangeId(2))?;
    let reach = base.map(|base| base.log.last_index());
    assert!(reach.is_some_and(|reach| reach >= committed), "range 2's base ends at {reach:?}");

    let ranges = Ranges::open(&config).await?;
    let Some(range) = ranges.get(RangeId(2)) else { bail!("range 2 is missing") };
    let driver = tokio::spawn(range.runtime.clone().run());
    wait_for_runtime_leader(&range.runtime).await?;
    range.runtime.read_index().await?;
    assert!(range.state.read().await.record(&KvName::new("test", "key")?)?.is_some());
    driver.abort();
    Ok(())
}
