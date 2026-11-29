//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Member identity across boots: clean shutdown and retiring unproven state.

use std::io;
use std::path::Path;

use fs_err as fs;
use tracing::{info, warn};

use super::{RaftMachine, RaftRuntime, RuntimeError};
use crate::config::NodeConfig;
use crate::incarnation::{MemberId, digest};
use crate::store::sync_dir;

impl RaftRuntime {
    /// Persist the Raft state and vouch for it in the incarnation counter.
    /// The caller has stopped every RPC and the driver, so nothing steps after the save.
    pub(crate) async fn shutdown(&self) -> Result<(), RuntimeError> {
        self.ensure_healthy()?;
        let mut machine = self.machine.lock().await;
        let RaftMachine { node, store } = &mut *machine;
        store.save(node.persistent())?;
        let digest = digest(store.persistent())?;
        self.config.durability.release(self.member, &digest).await?;
        info!(member = %self.member, "recorded a clean shutdown");
        Ok(())
    }

    pub(crate) fn member(&self) -> MemberId {
        self.member
    }
}

/// Move the state an unproven boot found into `stale-<incarnation>`, never to be opened as Raft state.
pub(super) fn retire(config: &NodeConfig, incarnation: u32) -> Result<(), RuntimeError> {
    let dir = config.stale_dir(incarnation);
    let moved = || -> io::Result<()> {
        fs::create_dir(&dir)?;
        for current in [config.raft_dir(), config.snapshot_dir()] {
            if let Some(name) = current.file_name().filter(|_| current.exists()) {
                fs::rename(&current, dir.join(name))?;
            }
        }
        sync_dir(&dir)?;
        sync_dir(Path::new(config.storage.data_dir.as_str()))
    };
    moved().map_err(|source| RuntimeError::Retire { dir: dir.clone(), source })?;
    warn!(dir = %dir.display(), "kept unproven Raft state aside");
    Ok(())
}
