//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Serves SQL over the Postgres wire protocol's simple-query flow: each
//! statement is parsed, bound, lowered and executed on the columnar segments,
//! and its rows go back in text encoding.

use std::fmt::Debug;
use std::sync::Arc;

use async_trait::async_trait;
use basisdb_columnar::exec::{ExecError, execute};
use basisdb_columnar::plan::{Scalar, Table};
use basisdb_columnar::segment::Segment;
use futures::{Sink, stream};
use pgwire::api::query::SimpleQueryHandler;
use pgwire::api::results::{DataRowEncoder, FieldFormat, FieldInfo, QueryResponse, Response};
use pgwire::api::store::PortalStore;
use pgwire::api::{ClientInfo, ClientPortalStore, PgWireServerHandlers, Type};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::messages::PgWireBackendMessage;
use sqlparser::ast::Statement;

use crate::logical::{LType, Logical};
use crate::{Error, bind, lower};

/// A statement that fails after it lowers.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(transparent)]
    Sql(#[from] Error),
    #[error(transparent)]
    Execute(#[from] ExecError),
    #[error("The executor stopped before it finished: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Encode(#[from] PgWireError),
}

impl ServeError {
    fn sqlstate(&self) -> &'static str {
        match self {
            Self::Sql(e) => e.sqlstate(),
            Self::Execute(_) | Self::Join(_) | Self::Encode(_) => "XX000",
        }
    }
}

/// Answers every connection from one table of segments held in memory.
pub struct Handler {
    segments: Arc<Vec<Segment>>,
}

impl Handler {
    pub fn new(segments: Vec<Segment>) -> Self {
        Self { segments: Arc::new(segments) }
    }

    async fn run(&self, statement: &Statement) -> Result<Response, ServeError> {
        let logical = bind(statement).map_err(Error::from)?;
        let plan = lower(&logical).map_err(Error::from)?;
        let fields = Arc::new(fields(&logical));
        let segments = Arc::clone(&self.segments);
        let table = tokio::task::spawn_blocking(move || execute(&plan, &segments)).await??;
        let rows = encode(&fields, &table)?;
        Ok(Response::Query(QueryResponse::new(fields, stream::iter(rows.into_iter().map(Ok)))))
    }
}

#[async_trait]
impl SimpleQueryHandler for Handler {
    async fn do_query<C>(&self, _client: &mut C, query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let statements = match crate::parse(query) {
            Ok(statements) => statements,
            Err(e) => return Ok(vec![error(&ServeError::Sql(e.into()))]),
        };
        let mut responses = Vec::with_capacity(statements.len());
        for statement in &statements {
            match self.run(statement).await {
                Ok(response) => responses.push(response),
                Err(e) => {
                    responses.push(error(&e));
                    break;
                }
            }
        }
        Ok(responses)
    }
}

impl PgWireServerHandlers for Handler {
    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        Arc::new(Self { segments: Arc::clone(&self.segments) })
    }
}

fn error(e: &ServeError) -> Response {
    Response::Error(Box::new(ErrorInfo::new("ERROR".into(), e.sqlstate().into(), e.to_string())))
}

/// The wire type of each output column, as the plan represents it: a
/// timestamp is unix microseconds.
fn fields(logical: &Logical) -> Vec<FieldInfo> {
    let exprs = match logical {
        Logical::Limit { input, .. } | Logical::Sort { input, .. } => return fields(input),
        Logical::Project { exprs, .. } => exprs,
        _ => return Vec::new(),
    };
    exprs
        .iter()
        .map(|(name, e)| {
            let ty = match e.ty() {
                LType::Json => Type::JSON,
                LType::Text => Type::TEXT,
                LType::Int | LType::Timestamptz => Type::INT8,
                LType::Numeric => Type::NUMERIC,
                LType::Bool => Type::BOOL,
                LType::Interval => Type::INTERVAL,
            };
            FieldInfo::new(name.clone(), None, None, ty, FieldFormat::Text)
        })
        .collect()
}

fn encode(
    fields: &Arc<Vec<FieldInfo>>,
    table: &Table,
) -> PgWireResult<Vec<pgwire::messages::data::DataRow>> {
    let mut encoder = DataRowEncoder::new(Arc::clone(fields));
    let mut rows = Vec::with_capacity(table.rows.len());
    for row in &table.rows {
        for value in row {
            match value {
                Scalar::Null => encoder.encode_field(&None::<i64>)?,
                Scalar::Bool(b) => encoder.encode_field(b)?,
                Scalar::Int(n) => encoder.encode_field(n)?,
                Scalar::Float(x) => encoder.encode_field(x)?,
                Scalar::Str(s) => encoder.encode_field(s)?,
            }
        }
        rows.push(encoder.take_row());
    }
    Ok(rows)
}
