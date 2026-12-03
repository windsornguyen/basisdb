//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Serves SQL over the Postgres wire protocol's simple-query flow: each
//! statement runs through [`session::execute`](crate::session::execute), and
//! its rows go back in text encoding. A JSON column, such as `data` or
//! `data -> 'commit'`, goes back as its JSON text.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::sync::Arc;

use async_trait::async_trait;
use basisdb_columnar::exec::ExecError;
use basisdb_columnar::segment::Segment;
use basisdb_mvcc::Value;
use bytes::BytesMut;
use futures::{Sink, stream};
use pgwire::api::auth::cleartext::CleartextPasswordAuthStartupHandler;
use pgwire::api::auth::{
    AuthSource, DefaultServerParameterProvider, LoginInfo, Password as StoredPassword,
    StartupHandler,
};
use pgwire::api::query::SimpleQueryHandler;
use pgwire::api::results::{DataRowEncoder, FieldFormat, FieldInfo, QueryResponse, Response, Tag};
use pgwire::api::store::PortalStore;
use pgwire::api::{ClientInfo, ClientPortalStore, NoopHandler, PgWireServerHandlers, Type};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};
use pgwire::types::ToSqlText;
use postgres_types::{IsNull, ToSql};
use sqlparser::ast::{Ident, Statement};
use tokio::net::TcpListener;

use crate::Error;
use crate::catalog::TableRows;
use crate::kv::{Kv, KvError};
use crate::logical::LType;
use crate::rows::RowError;
use crate::session::{self, Output};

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
    #[error(transparent)]
    Kv(#[from] KvError),
    #[error(transparent)]
    Rows(#[from] RowError),
    #[error("The executor stopped before it finished: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Encode(#[from] PgWireError),
}

impl ServeError {
    pub fn sqlstate(&self) -> &'static str {
        match self {
            Self::Sql(e) => e.sqlstate(),
            Self::Catalog(CatalogError::Unavailable(_)) => "57P03",
            Self::Execute(ExecError::TooManyRows { .. }) => "54000",
            Self::Kv(e) => e.sqlstate(),
            Self::Rows(e) => e.sqlstate(),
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

/// Answers every connection from one database: its document tables and its
/// KV store.
pub struct Handler<D> {
    db: Arc<D>,
    login: Login,
}

impl<D: Catalog + Kv> Handler<D> {
    pub fn new(db: Arc<D>, login: Login) -> Self {
        Self { db, login }
    }

    async fn run(&self, statement: &Statement) -> Result<Response, ServeError> {
        match session::execute(&*self.db, statement).await? {
            Output::Rows { columns, rows } => {
                let fields = Arc::new(fields(&columns));
                let rows = encode(&fields, &rows)?;
                Ok(Response::Query(QueryResponse::new(
                    fields,
                    stream::iter(rows.into_iter().map(Ok)),
                )))
            }
            Output::Affected { tag, rows } => {
                let rows = usize::try_from(rows).unwrap_or(usize::MAX);
                let tag = match tag {
                    // Postgres reports INSERT with the oid of a single row, always 0.
                    session::Tag::Insert => Tag::new("INSERT").with_oid(0),
                    session::Tag::Update => Tag::new("UPDATE"),
                    session::Tag::Delete => Tag::new("DELETE"),
                    session::Tag::CreateTable | session::Tag::DropTable => {
                        return Err(ServeError::Rows(RowError::Unsupported(
                            "a row count for DDL".into(),
                        )));
                    }
                };
                Ok(Response::Execution(tag.with_rows(rows)))
            }
            Output::Done { tag } => Ok(Response::Execution(Tag::new(match tag {
                session::Tag::CreateTable => "CREATE TABLE",
                session::Tag::DropTable => "DROP TABLE",
                session::Tag::Insert => "INSERT",
                session::Tag::Update => "UPDATE",
                session::Tag::Delete => "DELETE",
            }))),
        }
    }
}

#[async_trait]
impl<D: Catalog + Kv> SimpleQueryHandler for Handler<D> {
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

impl<D: Catalog + Kv> PgWireServerHandlers for Handler<D> {
    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        Arc::new(Self { db: Arc::clone(&self.db), login: self.login.clone() })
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

/// Answers every connection on `listener` from `db` once it passes `login`,
/// until accepting fails.
pub async fn serve<D: Catalog + Kv>(
    listener: TcpListener,
    db: Arc<D>,
    login: Login,
) -> std::io::Result<()> {
    let handler = Arc::new(Handler::new(db, login));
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

/// The wire type of each output column, as the engines represent it: a
/// timestamp is unix microseconds.
fn fields(columns: &[(String, LType)]) -> Vec<FieldInfo> {
    columns
        .iter()
        .map(|(name, ty)| {
            let ty = match ty {
                LType::Json => Type::JSON,
                LType::Text | LType::Unknown => Type::TEXT,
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
    rows: &[Vec<Value>],
) -> Result<Vec<pgwire::messages::data::DataRow>, ServeError> {
    let mut encoder = DataRowEncoder::new(Arc::clone(fields));
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        encode_row(&mut encoder, fields, row)?;
        out.push(encoder.take_row());
    }
    Ok(out)
}

/// Both wire formats use the Postgres text conversion for each SQL field.
trait FieldSink {
    fn push<T: ToSql + ToSqlText>(&mut self, value: &T, field: &FieldInfo) -> PgWireResult<()>;
}

impl FieldSink for DataRowEncoder {
    fn push<T: ToSql + ToSqlText>(&mut self, value: &T, _: &FieldInfo) -> PgWireResult<()> {
        self.encode_field(value)
    }
}

impl FieldSink for Vec<Option<String>> {
    fn push<T: ToSql + ToSqlText>(&mut self, value: &T, field: &FieldInfo) -> PgWireResult<()> {
        let mut buf = BytesMut::new();
        let cell = match value.to_sql_text(field.datatype(), &mut buf, field.format_options())? {
            IsNull::Yes => None,
            IsNull::No => Some(
                String::from_utf8(buf.into()).map_err(|e| PgWireError::ApiError(Box::new(e)))?,
            ),
        };
        self.push(cell);
        Ok(())
    }
}

fn encode_row(
    sink: &mut impl FieldSink,
    fields: &[FieldInfo],
    row: &[Value],
) -> Result<(), ServeError> {
    if row.len() != fields.len() {
        return Err(ServeError::Rows(RowError::Corrupt(format!(
            "result row has {} cells for {} columns",
            row.len(),
            fields.len()
        ))));
    }
    for (value, field) in row.iter().zip(fields.iter()) {
        match value {
            Value::Null => sink.push(&None::<i64>, field)?,
            // `->>` on a JSON boolean is the text `true`, not Postgres's `t`.
            Value::Bool(b) if *field.datatype() == Type::TEXT => {
                sink.push(&b.to_string(), field)?;
            }
            Value::Bool(b) => sink.push(b, field)?,
            Value::Int(n) => sink.push(n, field)?,
            Value::Float(x) => sink.push(&x.get(), field)?,
            Value::Str(s) => sink.push(s, field)?,
            other => {
                return Err(ServeError::Rows(RowError::Unsupported(format!(
                    "sending {other:?} as a SQL value"
                ))));
            }
        }
    }
    Ok(())
}

/// Reads a named table through the same SELECT executor as the SQL listener.
pub async fn read_table<D: Catalog + Kv>(
    db: &D,
    name: &str,
    limit: u32,
) -> Result<TableRows, ServeError> {
    let ident = Ident::with_quote('"', name);
    let statements =
        crate::parse(&format!("SELECT * FROM {ident} LIMIT {limit}")).map_err(Error::from)?;
    let [statement @ Statement::Query(_)] = statements.as_slice() else {
        return Err(ServeError::Rows(RowError::Unsupported(
            "table read must be one SELECT".into(),
        )));
    };
    let Output::Rows { columns, rows } = session::execute(db, statement).await? else {
        return Err(ServeError::Rows(RowError::Unsupported(
            "table read returned no result set".into(),
        )));
    };
    let fields = fields(&columns);
    let rows = rows
        .iter()
        .map(|row| {
            let mut cells = Vec::with_capacity(row.len());
            encode_row(&mut cells, &fields, row)?;
            Ok::<_, ServeError>(cells)
        })
        .collect::<Result<_, _>>()?;
    Ok(TableRows { columns: columns.into_iter().map(|(name, _)| name).collect(), rows })
}
