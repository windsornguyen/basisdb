//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Serves SQL over the Postgres wire protocol's simple-query flow: each
//! statement is parsed, bound, lowered and executed on the segments of the
//! table it names, and its rows go back in text encoding. A JSON column, such
//! as `data` or `data -> 'commit'`, goes back as its JSON text.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::sync::Arc;

use async_trait::async_trait;
use basisdb_columnar::exec::{ExecError, execute};
use basisdb_columnar::plan::{Scalar, Table};
use basisdb_columnar::segment::Segment;
use futures::{Sink, stream};
use pgwire::api::auth::cleartext::CleartextPasswordAuthStartupHandler;
use pgwire::api::auth::{
    AuthSource, DefaultServerParameterProvider, LoginInfo, Password as StoredPassword,
    StartupHandler,
};
use pgwire::api::query::SimpleQueryHandler;
use pgwire::api::results::{DataRowEncoder, FieldFormat, FieldInfo, QueryResponse, Response};
use pgwire::api::store::PortalStore;
use pgwire::api::{ClientInfo, ClientPortalStore, NoopHandler, PgWireServerHandlers, Type};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};
use sqlparser::ast::Statement;
use tokio::net::TcpListener;

use crate::logical::{LType, Logical};
use crate::{Error, bind, lower};

/// The tables a [`Handler`] answers from.
pub trait Catalog: Send + Sync + 'static {
    /// The table names, as of a read that sees every write acknowledged
    /// before the call.
    fn tables(&self) -> impl Future<Output = Result<BTreeSet<String>, CatalogError>> + Send;

    /// Every row of `table`, as segments.
    fn scan(&self, table: &str) -> impl Future<Output = Result<Vec<Segment>, CatalogError>> + Send;
}

/// A catalog that cannot answer.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// The catalog cannot serve a consistent read now, as on a node that is
    /// not the leader. Another node or a later attempt may succeed.
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Internal(String),
}

/// A statement that fails after it lowers.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(transparent)]
    Sql(#[from] Error),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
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
            Self::Catalog(CatalogError::Unavailable(_)) => "57P03",
            Self::Execute(ExecError::TooManyRows { .. }) => "54000",
            Self::Catalog(CatalogError::Internal(_))
            | Self::Execute(_)
            | Self::Join(_)
            | Self::Encode(_) => "XX000",
        }
    }
}

/// Checks the password a client presents at startup.
pub trait Password: Send + Sync + 'static {
    /// Whether `presented` is the password.
    fn verify(&self, presented: &[u8]) -> bool;
}

/// How a connection proves itself before its first query.
#[derive(Clone)]
pub enum Login {
    /// Every connection is trusted.
    Trust,
    /// A cleartext password of any user name, which a refusal answers with
    /// SQLSTATE 28P01.
    Password(Arc<dyn Password>),
}

/// Answers every connection from one catalog.
pub struct Handler<C> {
    catalog: Arc<C>,
    login: Login,
}

impl<C: Catalog> Handler<C> {
    pub fn new(catalog: Arc<C>, login: Login) -> Self {
        Self { catalog, login }
    }

    async fn run(&self, statement: &Statement) -> Result<Response, ServeError> {
        let tables = self.catalog.tables().await?;
        let logical = bind(statement, &|table| tables.contains(table)).map_err(Error::from)?;
        let plan = lower(&logical).map_err(Error::from)?;
        let fields = Arc::new(fields(&logical));
        let segments = self.catalog.scan(logical.table()).await?;
        let table = tokio::task::spawn_blocking(move || execute(&plan, &segments)).await??;
        let rows = encode(&fields, &table)?;
        Ok(Response::Query(QueryResponse::new(fields, stream::iter(rows.into_iter().map(Ok)))))
    }
}

#[async_trait]
impl<C: Catalog> SimpleQueryHandler for Handler<C> {
    async fn do_query<CI>(&self, _client: &mut CI, query: &str) -> PgWireResult<Vec<Response>>
    where
        CI: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        CI::PortalStore: PortalStore,
        CI::Error: Debug,
        PgWireError: From<<CI as Sink<PgWireBackendMessage>>::Error>,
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

impl<C: Catalog> PgWireServerHandlers for Handler<C> {
    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        Arc::new(Self { catalog: Arc::clone(&self.catalog), login: self.login.clone() })
    }

    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        Arc::new(match &self.login {
            Login::Trust => Startup::Trust(NoopHandler),
            Login::Password(password) => {
                Startup::Password(Box::new(CleartextPasswordAuthStartupHandler::new(
                    Verifier(Arc::clone(password)),
                    DefaultServerParameterProvider::default(),
                )))
            }
        })
    }
}

/// The startup flow a [`Login`] selects.
enum Startup {
    Trust(NoopHandler),
    Password(Box<CleartextPasswordAuthStartupHandler<Verifier, DefaultServerParameterProvider>>),
}

#[async_trait]
impl StartupHandler for Startup {
    async fn on_startup<CI>(
        &self,
        client: &mut CI,
        message: PgWireFrontendMessage,
    ) -> PgWireResult<()>
    where
        CI: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        CI::Error: Debug,
        PgWireError: From<<CI as Sink<PgWireBackendMessage>>::Error>,
    {
        match self {
            Self::Trust(handler) => handler.on_startup(client, message).await,
            Self::Password(handler) => handler.on_startup(client, message).await,
        }
    }
}

/// Adapts a [`Password`] to pgwire, whose cleartext flow asks it to verify.
struct Verifier(Arc<dyn Password>);

impl Debug for Verifier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Verifier")
    }
}

#[async_trait]
impl AuthSource for Verifier {
    async fn get_password(&self, login: &LoginInfo) -> PgWireResult<StoredPassword> {
        // The password is kept only as a digest, so there is none to return.
        Err(PgWireError::InvalidPassword(login.user().unwrap_or_default().to_owned()))
    }

    async fn verify_password(
        &self,
        login: &LoginInfo,
        presented_password: &[u8],
    ) -> PgWireResult<Option<()>> {
        if self.0.verify(presented_password) {
            Ok(None)
        } else {
            Err(PgWireError::InvalidPassword(login.user().unwrap_or_default().to_owned()))
        }
    }
}

/// Answers every connection on `listener` from `catalog` once it passes
/// `login`, until accepting fails.
pub async fn serve<C: Catalog>(
    listener: TcpListener,
    catalog: Arc<C>,
    login: Login,
) -> std::io::Result<()> {
    let handler = Arc::new(Handler::new(catalog, login));
    loop {
        let (socket, peer) = listener.accept().await?;
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            if let Err(error) = pgwire::tokio::process_socket(socket, None, handler).await {
                tracing::warn!(%peer, %error, "SQL connection failed");
            }
        });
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
        for (value, field) in row.iter().zip(fields.iter()) {
            match value {
                Scalar::Null => encoder.encode_field(&None::<i64>)?,
                // `->>` on a JSON boolean is the text `true`, not Postgres's `t`.
                Scalar::Bool(b) if *field.datatype() == Type::TEXT => {
                    encoder.encode_field(&b.to_string())?;
                }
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
