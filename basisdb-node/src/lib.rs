#![forbid(unsafe_code)]
//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! Top-level orchestration for BasisDB nodes.

mod admin;
mod auth;
mod browse;
mod command;
mod config;
mod runtime;
mod service;
mod snapshot;
mod store;
#[cfg(test)]
mod tests;
mod transport;

pub use auth::RaftKey;
pub use config::{NodeConfig, raft_config};

/// Launch the node's public KV API and Raft peer API.
pub async fn launch(config: NodeConfig) -> anyhow::Result<()> {
    service::launch(config).await
}
