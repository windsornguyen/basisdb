//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use anyhow::Result;
use basisdb_crypto::ClusterKey;
use std::path::Path;

use super::cluster::Cluster;
use super::{put_command, until};
use crate::command::{KvApplyResult, KvCommand};
use crate::range::Ranges;
use crate::v1::KvName;

const MARKER: &[u8] = b"encrypted-cluster-confidential-value";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn encrypted_clusters_install_snapshots_and_recover_every_replica() -> Result<()> {
    for runs in [false, true] {
        let dir = tempfile::tempdir()?;
        let key = ClusterKey::from_bytes(&[7; 32])?;
        let mut cluster = Cluster::start_encrypted(dir.path(), key, runs).await?;
        let group = cluster.group(&[0, 1]);
        let KvApplyResult::RegisterSession(session) =
            group.propose(KvCommand::RegisterSession).await?
        else {
            anyhow::bail!("unexpected registration result");
        };
        let mut expected = Vec::new();
        for sequence in 1_u64..=40 {
            expected = [MARKER, &sequence.to_le_bytes()].concat();
            let mut command = put_command(session.client_id, sequence, false);
            if let KvCommand::Put { body, .. } = &mut command {
                body.clone_from(&expected);
            }
            group.propose(command).await?;
        }
        cluster.launch(2)?;
        for node in 0..3 {
            until(&[&cluster.runtimes[node]], || async {
                let state = cluster.states[node].read().await.clone();
                let record = state.record(&KvName::new("test", "key")?).await?;
                Ok(record.is_some_and(|record| record.body == expected)
                    && (node != 2 || state.snapshots_installed > 0))
            })
            .await?;
        }
        drop(group);
        let cluster = cluster.restart().await?;
        for node in 0..3 {
            until(&[&cluster.runtimes[node]], || async {
                let state = cluster.states[node].read().await.clone();
                Ok(state
                    .record(&KvName::new("test", "key")?)
                    .await?
                    .is_some_and(|record| record.body == expected))
            })
            .await?;
            let mut missing = cluster.configs[node].clone();
            missing.encryption = None;
            assert!(Ranges::open(&missing).await.is_err());
            missing.encryption = Some(ClusterKey::from_bytes(&[8; 32])?);
            assert!(Ranges::open(&missing).await.is_err());
        }
        scan_files(dir.path())?;
    }
    Ok(())
}

fn scan_files(dir: &Path) -> Result<()> {
    for entry in fs_err::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            scan_files(&path)?;
        } else {
            let bytes = fs_err::read(&path)?;
            assert!(
                !bytes.windows(MARKER.len()).any(|part| part == MARKER),
                "plaintext in {}",
                path.display()
            );
            assert!(
                bytes.is_empty() || bytes.starts_with(b"BDBCRYPT"),
                "unencrypted file {}",
                path.display()
            );
        }
    }
    Ok(())
}
