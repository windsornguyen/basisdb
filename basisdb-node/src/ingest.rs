//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! HTTP routes for tables: ingest NDJSON with no schema, and count rows.
//!
//! An ingest is all or nothing. Every line must be a JSON object, or the
//! request fails naming the first bad line and nothing is proposed. Like a
//! `Put`, an ingest names a client session and a sequence, here as the query
//! parameters `client_id` and `sequence`, so a retry applies it once (§6.3).

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use basisdb_columnar::segment::{InvalidLines, Segment};
use connectrpc::ConnectError;
use dedalus_raft::LogIndex;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use serde::{Deserialize, Serialize};

use crate::command::{KvApplyResult, KvCommand};
use crate::service::KvApi;
use crate::tables::validate_table_name;
use crate::transport::MAX_COMMAND_BYTES;
use crate::v1::validate_mutation_request;

/// Body bytes per ingest.
pub(crate) const MAX_INGEST_BYTES: usize = 1 << 20;

/// Ingests in flight per node. One proposal batch is one WAL record, which
/// must fit a 64 MiB WAL segment.
pub(crate) const MAX_INGESTS_IN_FLIGHT: usize = 4;

/// The query parameters of an ingest.
#[derive(Deserialize)]
pub(crate) struct IngestSession {
    client_id: u64,
    sequence: u64,
}

#[derive(Serialize)]
pub(crate) struct Ingested {
    index: LogIndex,
    rows: usize,
}

#[derive(Serialize)]
pub(crate) struct Count {
    rows: usize,
}

/// `POST /v1/tables/{name}/ingest`: append the body's lines to the table.
pub(crate) async fn ingest(
    State(api): State<Arc<KvApi>>,
    Path(table): Path<String>,
    session: Result<Query<IngestSession>, QueryRejection>,
    body: Body,
) -> Result<Json<Ingested>, ConnectError> {
    validate_table_name(&table)?;
    let Query(IngestSession { client_id, sequence }) = session.map_err(|rejection| {
        ConnectError::invalid_argument(format!(
            "An ingest names its session as ?client_id=<id>&sequence=<n>: {}",
            rejection.body_text()
        ))
    })?;
    validate_mutation_request(client_id, sequence)?;
    let _permit = api.ingests.try_acquire().map_err(|_| {
        ConnectError::resource_exhausted(format!(
            "{MAX_INGESTS_IN_FLIGHT} ingests are already in flight on this node. \
             Retry after one finishes."
        ))
    })?;
    let lines = read_lines(body).await?;
    let command = KvCommand::Ingest { client_id, sequence, table, lines };
    check_entry_size(&command)?;
    match api.table_range().runtime.propose(command).await? {
        KvApplyResult::Ingest { index, rows } => Ok(Json(Ingested { index, rows })),
        _ => Err(ConnectError::internal("Raft ingest command mismatch")),
    }
}

/// `GET /v1/tables/{name}/count`: the table's rows, read linearizably.
pub(crate) async fn count(
    State(api): State<Arc<KvApi>>,
    Path(table): Path<String>,
) -> Result<Json<Count>, ConnectError> {
    validate_table_name(&table)?;
    let range = api.table_range();
    range.runtime.read_index().await?;
    let segments = range.tables.scan(&table, &range.state).await?;
    Ok(Json(Count { rows: segments.iter().map(Segment::rows).sum() }))
}

/// One request is one Raft entry, so its encoding must fit one Raft message.
/// JSON escaping grows a Bluesky body by about 11%, and at most twofold.
fn check_entry_size(command: &KvCommand) -> Result<(), ConnectError> {
    let bytes = serde_json::to_vec(command)
        .map_err(|error| ConnectError::internal(format!("Encoding the entry failed: {error}")))?
        .len();
    if bytes <= MAX_COMMAND_BYTES {
        return Ok(());
    }
    Err(ConnectError::invalid_argument(format!(
        "The body encodes to a {bytes}-byte log entry, over the limit of {MAX_COMMAND_BYTES} \
         bytes. Split it at line boundaries into smaller requests."
    )))
}

/// The body's lines, each checked to shred as a JSON object.
async fn read_lines(body: Body) -> Result<Vec<String>, ConnectError> {
    let bytes = match Limited::new(body, MAX_INGEST_BYTES).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(error) if error.downcast_ref::<LengthLimitError>().is_some() => {
            return Err(ConnectError::invalid_argument(format!(
                "The body exceeds the ingest limit of {MAX_INGEST_BYTES} bytes (1 MiB). \
                 Split it at line boundaries into requests of at most 1 MiB."
            )));
        }
        Err(error) => {
            return Err(ConnectError::invalid_argument(format!(
                "The body could not be read: {error}"
            )));
        }
    };
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|_| ConnectError::invalid_argument("The body is not UTF-8."))?;
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if lines.is_empty() {
        return Err(ConnectError::invalid_argument("The body holds no documents."));
    }
    tokio::task::spawn_blocking(move || {
        Segment::build(&lines, 1, InvalidLines::Reject)
            .map(|_| lines)
            .map_err(|error| ConnectError::invalid_argument(error.to_string()))
    })
    .await
    .map_err(|error| ConnectError::internal(format!("Checking the body stopped: {error}")))?
}
