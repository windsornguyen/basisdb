//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Propose expiration for the portion of each configured prefix a range owns.

use std::time::Duration;

use basisdb_storage::Span;
use tokio::time::{self, MissedTickBehavior};

use super::RaftRuntime;
use crate::command::KvCommand;
use crate::config::RetentionPolicy;
use crate::v1::prefix_end;

pub(super) async fn run(runtime: &RaftRuntime) {
    let config = runtime.config();
    let Ok(range) = usize::try_from(runtime.shared.range.0.saturating_sub(1)) else { return };
    let owned = Span {
        start: range
            .checked_sub(1)
            .and_then(|index| config.split_keys.get(index))
            .cloned()
            .unwrap_or_default(),
        end: config.split_keys.get(range).cloned(),
    };
    let tasks = config.retention.iter().map(|policy| schedule(runtime, &owned, policy));
    futures_util::future::join_all(tasks).await;
}

async fn schedule(runtime: &RaftRuntime, owned: &Span, policy: &RetentionPolicy) {
    let scope =
        owned.intersect(&Span { start: policy.prefix.clone(), end: prefix_end(&policy.prefix) });
    if scope.is_empty() {
        return;
    }
    let mut ticks = time::interval(Duration::from_millis(policy.period_ms));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        if !runtime.progress().is_leader {
            continue;
        }
        let result = runtime
            .propose(KvCommand::ExpirePrefix {
                prefix: policy.prefix.clone(),
                start: scope.start.clone(),
                end: scope.end.clone(),
                retain_ms: policy.retain_ms,
            })
            .await;
        if let Err(error) = result {
            tracing::debug!(%error, "retention proposal will retry on the next tick");
        }
    }
}
