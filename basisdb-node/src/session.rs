//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Client sessions (§6.3): each remembers its last mutation and result, so a
//! retried sequence returns the first result instead of applying twice.

use std::cmp::Ordering;

use basisdb_proto::generated::basisdb::kv::v1::{DeleteResponse, PutResponse, TxnResponse};
use connectrpc::ConnectError;
use dedalus_raft::LogIndex;
use serde::{Deserialize, Serialize};

use crate::command::KvState;
use crate::txn::TxnCommand;
use crate::v1::KvName;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct SessionState {
    sequence: u64,
    request: Option<MutationRequest>,
    result: Option<MutationResult>,
    pub(crate) last_active_ms: u64,
}

impl SessionState {
    pub(crate) fn new(now_ms: u64) -> Self {
        Self { last_active_ms: now_ms, ..Self::default() }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum MutationRequest {
    Put { name: KvName, body: Vec<u8>, if_match: String, if_none_match: bool },
    Delete { name: KvName, if_match: String },
    Txn(TxnCommand),
    Ingest { table: String, lines_sha256: [u8; 32] },
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum MutationResult {
    Put(#[serde(with = "protobuf")] PutResponse),
    Delete(#[serde(with = "protobuf")] DeleteResponse),
    Txn(#[serde(with = "protobuf")] TxnResponse),
    Ingest { index: LogIndex, rows: usize },
    Rejected(MutationRejection),
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum MutationRejection {
    KeyExists,
    EtagMismatch,
}

/// A response kept in its protobuf encoding, which the snapshot's binary format can carry.
mod protobuf {
    use buffa::Message;
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<M: Message, S: Serializer>(
        message: &M,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&message.encode_to_vec())
    }

    pub(super) fn deserialize<'de, M: Message, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<M, D::Error> {
        let bytes = Vec::<u8>::deserialize(deserializer)?;
        M::decode_from_slice(&bytes).map_err(D::Error::custom)
    }
}

impl MutationRejection {
    pub(crate) fn connect_error(self) -> ConnectError {
        match self {
            Self::KeyExists => ConnectError::failed_precondition("key already exists"),
            Self::EtagMismatch => ConnectError::failed_precondition("ETag precondition failed"),
        }
    }
}

impl KvState {
    /// The result recorded for `sequence`, if the session last applied it.
    pub(crate) fn cached(
        &self,
        client_id: u64,
        sequence: u64,
        request: &MutationRequest,
    ) -> Result<Option<MutationResult>, ConnectError> {
        let session = self.session(client_id)?;
        match sequence.cmp(&session.sequence) {
            // Figure 6.1, ClientRequest step 3: the response for this sequenceNum is discarded.
            Ordering::Less => Err(ConnectError::aborted("stale client sequence")),
            Ordering::Greater => Ok(None),
            // §6.3, Figure 6.1 ClientRequest step 4: an executed sequenceNum gets its
            // stored response without re-execution.
            Ordering::Equal => match (&session.request, &session.result) {
                (Some(cached), Some(result)) if cached == request => Ok(Some(result.clone())),
                (Some(_), Some(_)) => {
                    Err(ConnectError::aborted("sequence reused for different request"))
                }
                (None, None) => Err(ConnectError::internal("session cache is incomplete")),
                (Some(_), None) | (None, Some(_)) => {
                    Err(ConnectError::internal("session cache is inconsistent"))
                }
            },
        }
    }

    pub(crate) fn reject<T>(
        &mut self,
        client_id: u64,
        sequence: u64,
        request: MutationRequest,
        rejection: MutationRejection,
    ) -> Result<T, ConnectError> {
        self.record_result(client_id, sequence, request, MutationResult::Rejected(rejection))?;
        Err(rejection.connect_error())
    }

    // §6.3: a command with no record of its session is refused, not re-executed
    // (Figure 6.1, ClientRequest step 3).
    fn session(&self, client_id: u64) -> Result<&SessionState, ConnectError> {
        self.sessions
            .get(&client_id)
            .ok_or_else(|| ConnectError::invalid_argument("unknown client session"))
    }

    // Figure 6.1, ClientRequest step 6: save the output with sequenceNum and
    // discard any prior response for the client (§6.3).
    pub(crate) fn record_result(
        &mut self,
        client_id: u64,
        sequence: u64,
        request: MutationRequest,
        result: MutationResult,
    ) -> Result<(), ConnectError> {
        let now = self.clock_ms;
        let session = self
            .sessions
            .get_mut(&client_id)
            .ok_or_else(|| ConnectError::invalid_argument("unknown client session"))?;
        session.sequence = sequence;
        session.request = Some(request);
        session.result = Some(result);
        session.last_active_ms = now;
        Ok(())
    }
}
