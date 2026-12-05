//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! HTTP routes for tables: ingest NDJSON with no schema, count rows, and read the catalog.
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
use basisdb_sql::catalog::{self, CatalogTable};
use basisdb_sql::kv::KvError;
use basisdb_sql::serve::{CatalogError, ServeError};
use connectrpc::ConnectError;
use dedalus_raft::LogIndex;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use serde::{Deserialize, Serialize};

use crate::command::{KvApplyResult, KvCommand};
use crate::service::KvApi;
use crate::tables::validate_table_name;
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

/// `GET /v1/tables`: the SQL catalog visible to the connected node.
pub(crate) async fn list(
    State(api): State<Arc<KvApi>>,
) -> Result<Json<Vec<CatalogTable>>, ConnectError> {
    catalog::list(&*api).await.map(Json).map_err(table_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadRows {
    limit: Option<u32>,
}

/// `GET /v1/tables/{name}/rows` reads at most 200 rows in SQL column order.
pub(crate) async fn rows(
    State(api): State<Arc<KvApi>>,
    Path(name): Path<String>,
    query: Result<Query<ReadRows>, QueryRejection>,
) -> Result<Json<catalog::TableRows>, ConnectError> {
    let Query(query) = query.map_err(|e| ConnectError::invalid_argument(e.body_text()))?;
    let limit = query.limit.unwrap_or(catalog::DEFAULT_ROW_LIMIT);
    if !(1..=catalog::MAX_ROW_LIMIT).contains(&limit) {
        return Err(ConnectError::invalid_argument(format!(
            "limit must be between 1 and {}",
            catalog::MAX_ROW_LIMIT
        )));
    }
    if !catalog::valid_name(&name) {
        return Err(ConnectError::invalid_argument(
            basisdb_sql::SqlError::InvalidName(name).to_string(),
        ));
    }
    basisdb_sql::serve::read_table(&*api, &name, limit).await.map(Json).map_err(table_error)
}

fn table_error(error: ServeError) -> ConnectError {
    match error {
        ServeError::Catalog(CatalogError::Unavailable(message))
        | ServeError::Kv(KvError::Unavailable(message)) => ConnectError::unavailable(message),
        error if error.sqlstate() == "42P01" => ConnectError::not_found(error.to_string()),
        error => ConnectError::internal(error.to_string()),
    }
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
