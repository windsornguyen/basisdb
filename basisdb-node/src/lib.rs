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
mod incarnation;
mod ingest;
mod listener;
mod metrics;
mod range;
mod read_store;
mod recover;
mod runtime;
mod service;
mod session;
mod snapshot;
mod sql;
mod store;
mod tables;
#[cfg(test)]
mod tests;
mod tls;
mod token;
mod transport;
mod txn;
mod v1;
mod value;
mod versioned;
mod watch;

pub use auth::RaftKey;
pub use config::{NodeConfig, RetentionPolicy, STALE_PREFIX, StoreConfig, raft_config};
pub use incarnation::{Durability, IncarnationError, IncarnationStore, MemberId, Rollback, Slot};
pub use recover::{Recovered, force_new_cluster};
pub use tls::TlsConfig;
pub use token::{
    AdminToken, ClientAuth, InvalidAdminToken, InvalidTokenDigest, TokenDigest, new_token,
};

/// Launch the node's public KV API and Raft peer API.
pub async fn launch(config: NodeConfig) -> anyhow::Result<()> {
    Box::pin(service::launch(config)).await
}

/// Cluster key used by encrypted durable stores.
pub use basisdb_crypto::ClusterKey;
