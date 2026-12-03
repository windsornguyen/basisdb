//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Replicated KV commands and deterministic state-machine application.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use basisdb_mvcc::{Conflict, Store, Txn, TxnOutcome, VersionError};
use basisdb_proto::generated::basisdb::kv::v1::{
    CompactResponse, DeleteResponse, PutResponse, RegisterSessionResponse, TxnResponse,
};
use basisdb_storage::Engine;
use connectrpc::ConnectError;
use dedalus_raft::LogIndex;
use serde::{Deserialize, Serialize};

use crate::incarnation::{MemberId, Slot};
use crate::read_store::ReadStore;
use crate::session::SessionState;
use crate::txn::TxnCommand;
use crate::watch::Changes;

// Every replica must expire the same sessions, so the timeout is not configurable
// (§6.3: "session expiry must be deterministic").
const SESSION_TIMEOUT_MS: u64 = 10 * 60 * 1000;
const SESSION_SWEEP_INTERVAL_MS: u64 = SESSION_TIMEOUT_MS / 10;

/// One log entry: a command and the leader's wall-clock time when it was proposed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct KvEntry {
    pub(crate) at_ms: u64,
    pub(crate) command: KvCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum KvCommand {
    RegisterSession,
    Put {
        client_id: u64,
        sequence: u64,
        namespace: String,
        key: String,
        body: Vec<u8>,
        if_match: String,
        if_none_match: bool,
    },
    Delete {
        client_id: u64,
        sequence: u64,
        namespace: String,
        key: String,
        if_match: String,
    },
    /// Route `slot` to `raft_addr`, where `member` now serves it and answers clients at `client_addr`.
    SetPeer {
        slot: Slot,
        raft_addr: SocketAddr,
        client_addr: SocketAddr,
        member: MemberId,
    },
    /// Append JSON documents, one per line, to a table.
    Ingest {
        client_id: u64,
        sequence: u64,
        table: String,
        lines: Vec<String>,
    },
    /// A versioned transaction; a nonzero `client_id` makes its retries return the first result.
    Txn {
        client_id: u64,
        sequence: u64,
        txn: TxnCommand,
    },
    /// Discard history below `below`.
    Compact {
        below: LogIndex,
    },
    /// Expire the time-ordered prefix within this range's bounds.
    ExpirePrefix {
        prefix: Vec<u8>,
        start: Vec<u8>,
        end: Option<Vec<u8>>,
        retain_ms: u64,
    },
    /// Stop writes in this group before another group takes ownership.
    #[allow(dead_code)]
    FenceWrites {
        generation: u64,
    },
}

pub(crate) enum KvApplyResult {
    RegisterSession(RegisterSessionResponse),
    Put(PutResponse),
    Delete(DeleteResponse),
    SetPeer,
    Ingest {
        index: LogIndex,
        rows: usize,
    },
    Txn(TxnResponse),
    Compact(CompactResponse),
    Expired,
    #[allow(dead_code)]
    WritesFenced {
        index: LogIndex,
    },
}

/// The committed source boundary a destination snapshot must include.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WriteFence {
    pub(crate) generation: std::num::NonZeroU64,
    pub(crate) index: LogIndex,
}

/// A clone shares the store, which a snapshot image reads while the applier goes on.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct KvState {
    next_client_id: u64,
    /// Every version of every key, at the index of the entry that wrote it.
    /// A snapshot writes it after the rest of the state, version by version.
    #[serde(skip)]
    pub(crate) store: Arc<Store>,
    #[serde(skip)]
    pub(crate) runs: Option<basisdb_storage::Reader>,
    /// A received snapshot references the checkpoint by its digest.
    #[serde(skip)]
    pub(crate) snapshot_runs: Option<[u8; 32]>,
    #[serde(skip)]
    pub(crate) snapshot_hold: Option<Arc<fs_err::File>>,
    /// The index of the last applied entry. Entries that write no key leave
    /// the store's version behind it.
    pub(crate) applied: LogIndex,
    pub(crate) sessions: BTreeMap<u64, SessionState>,
    pub(crate) clock_ms: u64,
    last_sweep_ms: u64,
    pub(crate) peers: BTreeMap<Slot, SocketAddr>,
    /// The client API address of each slot, which a follower names when it refuses.
    pub(crate) clients: BTreeMap<Slot, SocketAddr>,
    /// The highest incarnation each slot has been routed to; a lower one is never admitted again.
    pub(crate) incarnations: BTreeMap<Slot, u32>,
    /// Every line ingested into each table, in log order.
    #[serde(default)]
    pub(crate) tables: BTreeMap<String, Vec<String>>,
    /// The ownership generation this group no longer serves writes for.
    /// Snapshot and run checkpoints record this separately for old images.
    #[serde(skip)]
    pub(crate) write_fence: Option<WriteFence>,
    /// What each applied entry wrote, for watchers.
    #[serde(skip)]
    pub(crate) changes: Changes,
    /// Snapshots this node installed from a leader since it started.
    #[serde(skip)]
    pub(crate) snapshots_installed: u64,
}

impl KvState {
    pub(crate) fn read_store(&self) -> ReadStore {
        self.runs.as_ref().map_or_else(
            || ReadStore::Memory(self.store.clone()),
            |reader| ReadStore::Runs(reader.clone()),
        )
    }

    pub(crate) fn new() -> Self {
        Self { next_client_id: 1, ..Self::default() }
    }

    /// An empty state whose watch feed holds `watch_buffer` entries.
    pub(crate) fn with_feed(watch_buffer: usize) -> Self {
        Self { changes: Changes::new(watch_buffer), ..Self::new() }
    }

    /// Apply the entry at `index`, which every key it writes takes as its revision.
    #[cfg(test)]
    pub(crate) async fn apply(
        &mut self,
        index: LogIndex,
        entry: KvEntry,
    ) -> Result<KvApplyResult, ConnectError> {
        self.apply_command(index, entry, None).await
    }

    pub(crate) async fn apply_command(
        &mut self,
        index: LogIndex,
        entry: KvEntry,
        engine: Option<&mut Engine>,
    ) -> Result<KvApplyResult, ConnectError> {
        self.applied = index;
        if self.write_fence.is_some()
            && matches!(
                &entry.command,
                KvCommand::RegisterSession
                    | KvCommand::Put { .. }
                    | KvCommand::Delete { .. }
                    | KvCommand::Ingest { .. }
                    | KvCommand::Txn { .. }
                    | KvCommand::Compact { .. }
                    | KvCommand::ExpirePrefix { .. }
            )
        {
            return Err(ConnectError::failed_precondition("range writes are fenced"));
        }
        if self.write_fence.is_none() {
            // Log time only moves forward, even when a new leader's clock lags the old one's.
            self.clock_ms = self.clock_ms.max(entry.at_ms);
            self.expire_sessions();
        }
        match entry.command {
            KvCommand::FenceWrites { generation } => {
                let generation = std::num::NonZeroU64::new(generation)
                    .ok_or_else(|| ConnectError::invalid_argument("fence generation is zero"))?;
                if let Some(fence) = self.write_fence {
                    if generation != fence.generation {
                        return Err(ConnectError::aborted(
                            "the source is already fenced for another generation",
                        ));
                    }
                    return Ok(KvApplyResult::WritesFenced { index: fence.index });
                }
                self.write_fence = Some(WriteFence { generation, index });
                Ok(KvApplyResult::WritesFenced { index })
            }

            // §6.3, Figure 6.1 RegisterClient: allocate a session in log order.
            KvCommand::RegisterSession => {
                let client_id = self.next_client_id()?;
                Ok(KvApplyResult::RegisterSession(RegisterSessionResponse {
                    client_id,
                    ..Default::default()
                }))
            }
            KvCommand::Put {
                client_id,
                sequence,
                namespace,
                key,
                body,
                if_match,
                if_none_match,
            } => {
                self.apply_put(
                    index,
                    client_id,
                    sequence,
                    &namespace,
                    &key,
                    body,
                    &if_match,
                    if_none_match,
                    engine,
                )
                .await
            }
            KvCommand::Delete { client_id, sequence, namespace, key, if_match } => {
                self.apply_delete(index, client_id, sequence, &namespace, &key, &if_match, engine)
                    .await
            }
            KvCommand::SetPeer { slot, raft_addr, client_addr, member } => {
                self.set_peer(slot, raft_addr, client_addr, member)
            }
            KvCommand::Ingest { client_id, sequence, table, lines } => {
                self.apply_ingest(index, client_id, sequence, table, lines)
            }
            KvCommand::Txn { client_id, sequence, txn } => {
                self.apply_txn(index, client_id, sequence, txn, engine).await
            }
            KvCommand::Compact { below } => self.apply_compact(below, engine),
            KvCommand::ExpirePrefix { mut prefix, start, end, retain_ms } => {
                if let Some(cutoff) = self.clock_ms.checked_sub(retain_ms) {
                    prefix.extend_from_slice(&cutoff.to_be_bytes());
                    let span = basisdb_storage::Span {
                        start,
                        end: end.filter(|end| end < &prefix).or(Some(prefix)),
                    };
                    let engine = engine.ok_or_else(|| {
                        ConnectError::failed_precondition("prefix retention requires sorted runs")
                    })?;
                    if !span.is_empty() {
                        engine.apply_range_tombstone(index, span.clone()).map_err(storage_error)?;
                        self.changes.replay_deletes(index, span);
                    }
                }
                Ok(KvApplyResult::Expired)
            }
        }
    }

    pub(crate) async fn apply_operations(
        &self,
        index: LogIndex,
        txn: Txn,
        engine: Option<&mut Engine>,
    ) -> Result<TxnOutcome, ConnectError> {
        let events = self.changes.events();
        match engine {
            Some(engine) => engine.apply(index, txn, events).await.map_err(storage_error),
            None => self.store.apply(index, txn, events).map_err(|error| conflict_error(&error)),
        }
    }

    fn set_peer(
        &mut self,
        slot: Slot,
        raft_addr: SocketAddr,
        client_addr: SocketAddr,
        member: MemberId,
    ) -> Result<KvApplyResult, ConnectError> {
        if member.slot() != slot {
            return Err(ConnectError::invalid_argument(format!(
                "member {member} does not occupy slot {slot}"
            )));
        }
        let highest = self.incarnations.get(&slot).copied().unwrap_or(0);
        if member.incarnation() < highest {
            return Err(ConnectError::failed_precondition(format!(
                "member {member} is older than incarnation {highest} of slot {slot}"
            )));
        }
        self.incarnations.insert(slot, member.incarnation());
        self.peers.insert(slot, raft_addr);
        self.clients.insert(slot, client_addr);
        Ok(KvApplyResult::SetPeer)
    }

    // §6.3: expire inactive sessions by the leader's time committed in the log.
    fn expire_sessions(&mut self) {
        if self.clock_ms.saturating_sub(self.last_sweep_ms) < SESSION_SWEEP_INTERVAL_MS {
            return;
        }
        self.last_sweep_ms = self.clock_ms;
        let now = self.clock_ms;
        self.sessions
            .retain(|_, session| now.saturating_sub(session.last_active_ms) <= SESSION_TIMEOUT_MS);
    }

    fn next_client_id(&mut self) -> Result<u64, ConnectError> {
        let client_id = self.next_client_id;
        self.next_client_id = self
            .next_client_id
            .checked_add(1)
            .ok_or_else(|| ConnectError::resource_exhausted("client id space exhausted"))?;
        self.sessions.insert(client_id, SessionState::new(self.clock_ms));
        Ok(client_id)
    }
}

pub(crate) fn version_error(error: VersionError) -> ConnectError {
    let message = match error {
        VersionError::Compacted { requested, watermark } => {
            format!("revision {requested} is compacted; the compaction watermark is {watermark}")
        }
        VersionError::Future { requested, applied } => {
            format!("revision {requested} is ahead of applied {applied}")
        }
    };
    ConnectError::out_of_range(message)
}

pub(crate) fn storage_error(error: basisdb_storage::Error) -> ConnectError {
    match error {
        basisdb_storage::Error::Version(error) => version_error(error),
        basisdb_storage::Error::Conflict(conflict) => conflict_error(&conflict),
        error => ConnectError::internal("versioned storage failed").with_source(error),
    }
}

/// A transaction the store refuses before writing anything.
pub(crate) fn conflict_error(conflict: &Conflict) -> ConnectError {
    match conflict {
        Conflict::DuplicateKey { .. }
        | Conflict::Unordered { .. }
        | Conflict::InvalidReference { .. }
        | Conflict::InvalidPatch { .. }
        | Conflict::JsonTooLarge { .. } => ConnectError::invalid_argument(conflict.to_string()),
        Conflict::NotBytes { .. }
        | Conflict::InvalidCounter { .. }
        | Conflict::InvalidJson { .. } => ConnectError::failed_precondition(conflict.to_string()),
        Conflict::JsonGuardFailed { .. } => {
            let detail = basisdb_proto::generated::basisdb::kv::v1::JsonGuardFailed::default();
            ConnectError::failed_precondition(conflict.to_string()).with_detail(
                connectrpc::ErrorDetail::from_message("basisdb.kv.v1.JsonGuardFailed", &detail),
            )
        }
        Conflict::CounterOverflow { .. } | Conflict::ReferenceOverflow { .. } => {
            ConnectError::out_of_range(conflict.to_string())
        }
        Conflict::VersionNotIncreasing { .. } => ConnectError::internal(conflict.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use basisdb_storage::EngineOptions;
    use object_store::memory::InMemory;

    use super::*;
    use crate::v1::KvName;

    #[tokio::test]
    async fn run_applies_keep_sessions_and_use_only_the_disk_engine() -> Result<()> {
        let mut engine =
            Engine::open(Arc::new(InMemory::new()), "replica".into(), EngineOptions::default())
                .await?;
        let mut state = KvState::new();
        state.runs = Some(engine.reader().clone());
        let entry = |command| KvEntry { at_ms: 0, command };
        state.apply_command(1, entry(KvCommand::RegisterSession), Some(&mut engine)).await?;
        let command = KvCommand::Put {
            client_id: 1,
            sequence: 1,
            namespace: "test".into(),
            key: "key".into(),
            body: b"value".to_vec(),
            if_match: String::new(),
            if_none_match: true,
        };
        state.apply_command(2, entry(command.clone()), Some(&mut engine)).await?;
        engine.flush(2).await?;
        let result = state.apply_command(3, entry(command), Some(&mut engine)).await?;
        assert!(matches!(result, KvApplyResult::Put(reply) if reply.generation == 2));
        assert_eq!(state.store.bytes(), 0);
        let name = KvName::new("test", "key")?;
        assert_eq!(state.record(&name).await?.unwrap().body, b"value");
        Ok(())
    }
}
