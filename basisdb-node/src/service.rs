//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Public KV service and node lifecycle.

use std::ops::Bound;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router as AxumRouter;
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post};
use basisdb_proto::generated::basisdb::admin::v1::AdminServiceExt;
use basisdb_proto::generated::basisdb::kv::v1::{
    CompactRequest, CompactResponse, DeleteRequest, DeleteResponse, GetRequest, GetResponse,
    HeadRequest, HeadResponse, KvService, KvServiceExt, ListNamespacesRequest,
    ListNamespacesResponse, ListRequest, ListResponse, PutRequest, PutResponse, RangeRequest,
    RangeResponse, RangeStatus, RegisterSessionRequest, RegisterSessionResponse, StatusRequest,
    StatusResponse, TxnRequest, TxnResponse, WatchRequest, WatchResponse,
};
use basisdb_storage::Snapshot;
use connectrpc::{
    ConnectError, RequestContext, Response, Router as ConnectRouter, ServiceRequest, ServiceResult,
    ServiceStream,
};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, watch};
use tokio::time::Instant;
use tracing::{info, instrument};

use crate::command::{KvApplyResult, KvCommand, storage_error};
use crate::config::NodeConfig;
use crate::directory::RouteHint;
use crate::ingest::MAX_INGESTS_IN_FLIGHT;
use crate::listener::{Capped, client_connections};
use crate::range::{Range, Ranges};
use crate::transport::raft_app;
use crate::v1::{
    KvName, KvRecord, body_len, key_not_found, validate_etag, validate_mutation_request,
    validate_put_preconditions, validate_value,
};

#[derive(Clone)]
pub(crate) struct KvApi {
    pub(crate) ranges: Arc<Ranges>,
    pub(crate) ingests: Arc<Semaphore>,
    /// When this process started serving, which `Status` reports as its uptime.
    pub(crate) started: Instant,
}

impl KvApi {
    pub(crate) fn new(ranges: Arc<Ranges>) -> Self {
        let ingests = Arc::new(Semaphore::new(MAX_INGESTS_IN_FLIGHT));
        Self { ranges, ingests, started: Instant::now() }
    }

    /// The range serving tables; tables are not split across ranges.
    pub(crate) fn table_range(&self) -> &Range {
        self.ranges.first()
    }
}

#[instrument(skip_all)]
pub(crate) async fn launch(config: NodeConfig) -> Result<()> {
    let ranges = Arc::new(Ranges::open(&config).await?);
    let api = Arc::new(KvApi::new(ranges.clone()));
    let client_app = kv_app(api.clone());
    let raft_app = raft_app(ranges.clone());
    let client_connections = client_connections()?;
    let client_listener = TcpListener::bind(config.bind(config.client_addr))
        .await
        .with_context(|| format!("binding BasisDB KV API to {}", config.client_addr))?;
    let raft_listener = TcpListener::bind(config.bind(config.raft_addr))
        .await
        .with_context(|| format!("binding BasisDB Raft API to {}", config.raft_addr))?;
    let sql_listener = match config.sql_addr {
        Some(addr) => Some(
            TcpListener::bind(config.bind(addr))
                .await
                .with_context(|| format!("binding BasisDB SQL to {addr}"))?,
        ),
        None => None,
    };

    info!(
        member = %ranges.first().runtime.member(),
        ranges = ranges.iter().count(),
        client_addr = %config.client_addr,
        client_connections,
        raft_addr = %config.raft_addr,
        sql_addr = ?config.sql_addr,
        peer_count = config.peers.len(),
        data_dir = config.storage.data_dir.as_str(),
        "serving BasisDB KV API"
    );

    let slots = Arc::new(Semaphore::new(client_connections));
    let client_listener = crate::tls::Secure::new(
        Capped::with_slots(client_listener, slots.clone()),
        config.tls.as_ref().map(|tls| tls.client_server.clone()),
    );
    let raft_listener = crate::tls::Secure::new(
        Capped::with_slots(raft_listener, slots),
        config.tls.as_ref().map(|tls| tls.peer_server.clone()),
    );
    let (stop, stopping) = watch::channel(());
    let drained = |mut stopping: watch::Receiver<()>| async move {
        let _ = stopping.changed().await;
    };
    let serving = async {
        tokio::try_join!(
            async {
                tokio::select! {
                    result = crate::meta::run(&ranges) => result.context("loading the range directory"),
                    () = drained(stopping.clone()) => Ok(()),
                }
            },
            async {
                axum::serve(client_listener, client_app)
                    .with_graceful_shutdown(drained(stopping.clone()))
                    .await
                    .context("serving KV API")
            },
            async {
                axum::serve(raft_listener, raft_app)
                    .with_graceful_shutdown(drained(stopping.clone()))
                    .await
                    .context("serving Raft API")
            },
            async {
                let Some(listener) = sql_listener else {
                    return Ok(());
                };
                tokio::select! {
                    served = basisdb_sql::serve::serve(listener, api, config.auth.sql_login()) => {
                        served.context("serving SQL")
                    }
                    () = drained(stopping.clone()) => Ok(()),
                }
            },
        )
    };
    // Boxed, so the selects below can poll it in place and shutdown can await it to the end.
    let mut driving = Box::pin(async {
        let runs = ranges.all().map(|range| range.runtime.clone().run());
        futures_util::future::try_join_all(runs).await.context("driving Raft runtime")
    });
    tokio::pin!(serving);
    tokio::select! {
        served = &mut serving => served.map(|_| ())?,
        driven = &mut driving => drop(driven?),
        signalled = shutdown_signal() => signalled?,
    }
    info!("stopping: draining RPCs");
    let _ = stop.send(());
    ranges.transport().stop();
    // The drivers keep stepping while in-flight RPCs finish. Then each loop is told to stop and
    // returns once it holds no work, so no WAL group is dropped half written.
    let driven = tokio::select! {
        served = &mut serving => served.map(|_| false)?,
        driven = &mut driving => driven.map(|_| true)?,
    };
    if !driven {
        for range in ranges.all() {
            range.runtime.stop();
        }
        driving.await?;
    }
    ranges.shutdown(&config).await.context("recording a clean shutdown")?;
    Ok(())
}

/// Resolve on SIGTERM, which Dedalus Machines send before sleep, or on ctrl-c.
async fn shutdown_signal() -> Result<()> {
    let mut terminate = signal(SignalKind::terminate()).context("installing SIGTERM handler")?;
    tokio::select! {
        interrupted = tokio::signal::ctrl_c() => interrupted.context("waiting for ctrl-c"),
        _ = terminate.recv() => Ok(()),
    }
}

pub(crate) fn kv_app(api: Arc<KvApi>) -> AxumRouter {
    let kv = KvServiceExt::register(api.clone(), ConnectRouter::new());
    let connect = AdminServiceExt::register(api.clone(), kv);
    let auth = Arc::new(api.ranges.first().runtime.config().auth.clone());
    // Routes added after the layer, the health and readiness probes, need no token.
    AxumRouter::new()
        .route("/v1/tables/{name}/ingest", post(crate::ingest::ingest))
        .route("/v1/tables/{name}/count", get(crate::ingest::count))
        .route("/metrics", get(crate::metrics::metrics))
        .fallback_service(connect.into_axum_service())
        .layer(from_fn_with_state(auth, crate::token::require_token))
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(crate::metrics::readyz))
        .with_state(api)
}

#[allow(refining_impl_trait)]
impl KvService for KvApi {
    async fn list_namespaces(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, ListNamespacesRequest>,
    ) -> ServiceResult<ListNamespacesResponse> {
        let limit = crate::browse::page_limit(request.limit)?;
        crate::browse::validate_namespace_cursor(request.start_after)?;
        let mut pages = Vec::new();
        for range in self.ranges.iter() {
            range.runtime.read_index().await?;
            let state = range.state.read().await;
            let store = state.read_store();
            let pin = store.pin(store.applied()).map_err(storage_error)?;
            drop(state);
            pages.push(crate::browse::namespaces(&pin, request.start_after, limit).await?);
        }
        Response::ok(crate::browse::merge_namespaces(pages, limit))
    }

    async fn list(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, ListRequest>,
    ) -> ServiceResult<ListResponse> {
        let limit = crate::browse::page_limit(request.limit)?;
        crate::browse::validate_list(request.namespace, request.prefix, request.start_after)?;
        let range =
            self.ranges.for_span(&crate::browse::list_range(request.namespace, request.prefix))?;
        self.ranges.check_route(range, RouteHint::parse(ctx.headers())?)?;
        range.runtime.read_index().await?;
        let state = range.state.read().await;
        let store = state.read_store();
        let pin = store.pin(store.applied()).map_err(storage_error)?;
        drop(state);
        Response::ok(
            crate::browse::entries(
                &pin,
                request.namespace,
                request.prefix,
                request.start_after,
                limit,
            )
            .await?,
        )
    }

    async fn register_session(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, RegisterSessionRequest>,
    ) -> ServiceResult<RegisterSessionResponse> {
        let range = self.ranges.for_key(request.key)?;
        self.ranges.check_route(range, RouteHint::parse(ctx.headers())?)?;
        match range.runtime.propose(KvCommand::RegisterSession).await? {
            KvApplyResult::RegisterSession(response) => Response::ok(response),
            _ => Err(ConnectError::internal("Raft session command mismatch")),
        }
    }

    async fn head(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, HeadRequest>,
    ) -> ServiceResult<HeadResponse> {
        let name = KvName::new(request.namespace, request.key)?;
        let record = self.read(&name, RouteHint::parse(ctx.headers())?).await?;
        Response::ok(HeadResponse {
            namespace: name.namespace,
            key: name.key,
            etag: record.etag,
            generation: record.generation,
            size: body_len(&record.body)?,
            ..Default::default()
        })
    }

    async fn get(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, GetRequest>,
    ) -> ServiceResult<GetResponse> {
        let name = KvName::new(request.namespace, request.key)?;
        let record = self.read(&name, RouteHint::parse(ctx.headers())?).await?;
        Response::ok(GetResponse {
            namespace: name.namespace,
            key: name.key,
            etag: record.etag,
            generation: record.generation,
            size: body_len(&record.body)?,
            body: record.body,
            ..Default::default()
        })
    }

    async fn put(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, PutRequest>,
    ) -> ServiceResult<PutResponse> {
        validate_mutation_request(request.client_id, request.sequence)?;
        validate_put_preconditions(request.if_match, request.if_none_match)?;
        validate_value(request.body)?;
        let name = KvName::new(request.namespace, request.key)?;
        let store_key = name.store_key();
        let range = self.ranges.for_key(&store_key)?;
        self.ranges.check_route(range, RouteHint::parse(ctx.headers())?)?;
        admit_puts(range, store_key.len() + request.body.len()).await?;

        let command = KvCommand::Put {
            client_id: request.client_id,
            sequence: request.sequence,
            namespace: request.namespace.to_owned(),
            key: request.key.to_owned(),
            body: request.body.to_vec(),
            if_match: request.if_match.to_owned(),
            if_none_match: request.if_none_match,
        };
        match range.runtime.propose(command).await? {
            KvApplyResult::Put(response) => Response::ok(response),
            _ => Err(ConnectError::internal("Raft put command mismatch")),
        }
    }

    async fn delete(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, DeleteRequest>,
    ) -> ServiceResult<DeleteResponse> {
        validate_mutation_request(request.client_id, request.sequence)?;
        validate_etag(request.if_match)?;
        let range =
            self.ranges.for_key(&KvName::new(request.namespace, request.key)?.store_key())?;

        self.ranges.check_route(range, RouteHint::parse(ctx.headers())?)?;
        let command = KvCommand::Delete {
            client_id: request.client_id,
            sequence: request.sequence,
            namespace: request.namespace.to_owned(),
            key: request.key.to_owned(),
            if_match: request.if_match.to_owned(),
        };
        match range.runtime.propose(command).await? {
            KvApplyResult::Delete(response) => Response::ok(response),
            _ => Err(ConnectError::internal("Raft delete command mismatch")),
        }
    }

    async fn status(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, StatusRequest>,
    ) -> ServiceResult<StatusResponse> {
        let ranges = self.range_statuses().await?;
        let first = &ranges[0];
        let state = self.ranges.first().state.read().await;
        Response::ok(StatusResponse {
            node_id: self.ranges.first().runtime.member().node().0,
            mode: first.mode.clone(),
            key_count: first.key_count,
            store_bytes: first.store_bytes,
            limit_bytes: self.ranges.first().runtime.config().store.max_bytes,
            ranges,
            applied_index: state.applied,
            compaction_watermark: state.read_store().watermark(),
            snapshots_installed: state.snapshots_installed,
            uptime_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            ..Default::default()
        })
    }
    async fn range(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, RangeRequest>,
    ) -> ServiceResult<RangeResponse> {
        Response::ok(
            self.range_routed(request.to_owned_message(), RouteHint::parse(ctx.headers())?).await?,
        )
    }

    async fn txn(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, TxnRequest>,
    ) -> ServiceResult<TxnResponse> {
        Response::ok(
            self.txn_routed(request.to_owned_message(), RouteHint::parse(ctx.headers())?).await?,
        )
    }

    async fn watch(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, WatchRequest>,
    ) -> ServiceResult<ServiceStream<WatchResponse>> {
        Response::ok(
            self.watch_routed(request.to_owned_message(), RouteHint::parse(ctx.headers())?).await?,
        )
    }

    async fn compact(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, CompactRequest>,
    ) -> ServiceResult<CompactResponse> {
        Response::ok(self.compact_below(request.to_owned_message()).await?)
    }
}

impl KvApi {
    /// Every range this node hosts, in key order.
    pub(crate) async fn range_statuses(&self) -> Result<Vec<RangeStatus>, ConnectError> {
        let mut statuses = Vec::new();
        for range in self.ranges.iter() {
            statuses.push(range_status(range, self.ranges.generation(range)).await?);
        }
        Ok(statuses)
    }

    /// The newest record of `name`, read linearizably.
    async fn read(&self, name: &KvName, hint: Option<RouteHint>) -> Result<KvRecord, ConnectError> {
        let range = self.ranges.for_key(&name.store_key())?;
        self.ranges.check_route(range, hint)?;
        range.runtime.read_index().await?;
        let state = range.state.read().await;
        let store = state.read_store();
        let pin = store.pin(store.applied()).map_err(storage_error)?;
        drop(state);
        pin.get(&name.store_key())
            .await
            .map_err(storage_error)?
            .map(KvRecord::new)
            .transpose()?
            .ok_or_else(key_not_found)
    }
}

async fn range_status(range: &Range, generation: u64) -> Result<RangeStatus, ConnectError> {
    let mode = range.runtime.mode();
    let leader_slot = range.runtime.progress().leader_slot.unwrap_or(0);
    let state = range.state.read().await;
    let store = state.read_store();
    let pin = store.pin(store.applied()).map_err(storage_error)?;
    let mut status = RangeStatus {
        range_id: range.id.0,
        generation,
        start_key: range.span.start.clone(),
        end_key: range.span.end.clone().unwrap_or_default(),
        mode,
        leader_slot,
        store_bytes: store.bytes(),
        applied_index: state.applied,
        compaction_watermark: state.read_store().watermark(),
        snapshots_installed: state.snapshots_installed,
        ..Default::default()
    };
    drop(state);
    status.key_count = usize_to_u64(
        Snapshot::count(&pin, &(Bound::<Vec<u8>>::Unbounded, Bound::Unbounded))
            .await
            .map_err(storage_error)?,
    )?;
    Ok(status)
}

/// Refuse writes that would put a range's store past its size limit. Only
/// the leader admits, and never the applier, so replicas whose limits
/// differ still apply the same log.
pub(crate) async fn admit_puts(range: &Range, bytes: usize) -> Result<(), ConnectError> {
    // A full range must admit deletes so it can reclaim space.
    if bytes == 0 {
        return Ok(());
    }
    let used = range.state.read().await.read_store().bytes();
    let limit = range.runtime.config().store.max_bytes;
    if used.saturating_add(bytes as u64) > limit {
        return Err(ConnectError::resource_exhausted(format!(
            "database is full: {used} of {limit} bytes"
        )));
    }
    Ok(())
}

fn usize_to_u64(value: usize) -> Result<u64, ConnectError> {
    u64::try_from(value).map_err(|_| ConnectError::resource_exhausted("key count overflow"))
}
