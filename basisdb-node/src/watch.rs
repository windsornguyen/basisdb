//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Watch: read a range's history from the store, then follow what the
//! applier publishes.
//!
//! etcd's synced and unsynced watchers (`server/storage/mvcc/watchable_store.go`):
//! a watcher behind the shared feed reads the store in pages until it reaches
//! the applied revision, then follows the feed again. It falls behind at its
//! start, when it trails the feed by more than `CHANGES_BUFFER` entries, and
//! when a snapshot replaces the state and its feed. A watcher subscribes
//! before it reads the store and skips what it has passed, so no event is
//! lost or repeated across the switch. Only compaction past the next revision
//! it needs ends it.

use std::collections::VecDeque;
use std::ops::RangeBounds;
use std::sync::Arc;

use basisdb_mvcc::{Event, Events, KeyRange, Version};
use basisdb_proto::generated::basisdb::kv::v1::{
    Event as WireEvent, KeyValue as WireKeyValue, WatchRequest, WatchResponse, event::EventType,
};
use basisdb_storage::Span;
use connectrpc::{ConnectError, ServiceStream};
use futures_util::stream;
use tokio::sync::RwLock;
use tokio::sync::broadcast::{self, Receiver, error::RecvError};

use crate::command::{KvState, storage_error};
use crate::service::KvApi;
use crate::versioned::key_range;

/// Applied entries a watcher may trail the feed by before it reads the store,
/// unless `[testing] watch_buffer` sets another.
pub(crate) const CHANGES_BUFFER: usize = 4096;

/// Revisions one page of a catch-up reads under the state lock.
const CATCH_UP_REVISIONS: Version = 4096;

/// What one applied entry wrote, every event at the entry's revision.
#[derive(Clone)]
enum Changed {
    Events(Arc<Vec<Event>>),
    Deletes { revision: Version, span: Arc<Span> },
}

/// The applier's feed of writes. Installing a snapshot replaces the state
/// and this sender with it.
#[derive(Clone)]
pub(crate) struct Changes(broadcast::Sender<Changed>);

impl Default for Changes {
    fn default() -> Self {
        Self::new(CHANGES_BUFFER)
    }
}

impl Changes {
    /// A feed that holds `capacity` entries for its slowest watcher.
    pub(crate) fn new(capacity: usize) -> Self {
        Self(broadcast::channel(capacity).0)
    }

    pub(crate) fn publish(&self, events: Vec<Event>) {
        if events.is_empty() {
            return;
        }
        // An error only means that no one is watching.
        let _ = self.0.send(Changed::Events(Arc::new(events)));
    }

    pub(crate) fn replay_deletes(&self, revision: Version, span: Span) {
        let _ = self.0.send(Changed::Deletes { revision, span: Arc::new(span) });
    }

    /// What the applier collects. A watcher subscribes under the state lock
    /// the applier holds, and one that subscribes later catches up from the
    /// store, so with no receiver now no one reads this entry's events.
    pub(crate) fn events(&self) -> Events {
        if self.0.receiver_count() == 0 { Events::Skip } else { Events::Collect }
    }

    fn subscribe(&self) -> Receiver<Changed> {
        self.0.subscribe()
    }
}

/// A watch: the feed it follows, its range, the last revision it has
/// passed, and the revisions it read from the store but has not sent yet.
struct Following {
    state: Arc<RwLock<KvState>>,
    changes: Receiver<Changed>,
    keys: KeyRange,
    last: Version,
    behind: bool,
    ready: VecDeque<Vec<Event>>,
}

impl KvApi {
    #[cfg(test)]
    pub(crate) async fn watch_from(
        &self,
        request: WatchRequest,
    ) -> Result<ServiceStream<WatchResponse>, ConnectError> {
        self.watch_routed(request, None).await
    }

    pub(crate) async fn watch_routed(
        &self,
        request: WatchRequest,
        hint: Option<crate::directory::RouteHint>,
    ) -> Result<ServiceStream<WatchResponse>, ConnectError> {
        let keys = key_range(&request.key, &request.range_end)?;
        let range = self.ranges.for_span(&keys)?;
        self.ranges.check_route(range, hint)?;
        let state = range.state.read().await;
        let changes = state.changes.subscribe();
        let last = match request.start_revision {
            0 => state.read_store().applied(),
            start => start - 1,
        };
        drop(state);
        let mut following = Following {
            state: range.state.clone(),
            changes,
            keys,
            last,
            behind: true,
            ready: VecDeque::new(),
        };
        // The first page reads here, so a compacted start fails the call itself.
        following.catch_up().await?;
        let live = stream::unfold(Some(following), |following| async move {
            let mut following = following?;
            let next = following.next().await;
            let more = next.is_ok().then_some(following);
            Some((next, more))
        });
        Ok(Box::pin(live))
    }
}

impl Following {
    /// The next revision that wrote into the range, or the compaction that
    /// ends the watch.
    async fn next(&mut self) -> Result<WatchResponse, ConnectError> {
        loop {
            if let Some(events) = self.ready.pop_front() {
                return Ok(response(&events));
            }
            if self.behind {
                self.catch_up().await?;
                continue;
            }
            match self.changes.recv().await {
                Ok(Changed::Events(changed)) => {
                    if let Some(events) = self.pass(&changed) {
                        return Ok(response(&events));
                    }
                }
                Ok(Changed::Deletes { revision, span }) if revision > self.last => {
                    if Span::of(&self.keys).overlaps(&span) {
                        self.behind = true;
                    } else {
                        self.last = revision;
                    }
                }
                Ok(Changed::Deletes { .. }) => {}
                // The receiver resumes at the oldest entry it still holds.
                Err(RecvError::Lagged(_)) => self.behind = true,
                Err(RecvError::Closed) => {
                    self.changes = self.state.read().await.changes.subscribe();
                    self.behind = true;
                }
            }
        }
    }

    /// Read the next page of history from the store, and rejoin the feed
    /// once the page reaches the applied revision.
    async fn catch_up(&mut self) -> Result<(), ConnectError> {
        let state = self.state.read().await;
        let store = state.read_store();
        let applied = store.applied();
        let end = applied.min(self.last.saturating_add(CATCH_UP_REVISIONS));
        drop(state);
        let events = store.events(&self.keys, self.last + 1..=end).await.map_err(storage_error)?;
        self.ready.extend(by_revision(events));
        self.last = self.last.max(end);
        self.behind = end < applied;
        Ok(())
    }

    /// The events of `changed` in the range, unless the watch passed its revision already.
    fn pass(&mut self, changed: &[Event]) -> Option<Vec<Event>> {
        let revision = changed.first()?.revision;
        if revision <= self.last {
            return None;
        }
        self.last = revision;
        let events: Vec<Event> =
            changed.iter().filter(|event| self.keys.contains(&event.key)).cloned().collect();
        (!events.is_empty()).then_some(events)
    }
}

/// Events in revision order, grouped by revision.
fn by_revision(events: Vec<Event>) -> Vec<Vec<Event>> {
    let mut groups: Vec<Vec<Event>> = Vec::new();
    for event in events {
        match groups.last_mut() {
            Some(group) if group[0].revision == event.revision => group.push(event),
            _ => groups.push(vec![event]),
        }
    }
    groups
}

/// One revision's events as a watch message.
fn response(events: &[Event]) -> WatchResponse {
    let revision = events.last().map_or(0, |event| event.revision);
    let events = events.iter().cloned().map(wire_event).collect();
    WatchResponse { revision, events, ..Default::default() }
}

fn wire_event(event: Event) -> WireEvent {
    let (r#type, kv) = match event.record {
        Some(record) => (
            EventType::EVENT_TYPE_PUT,
            crate::versioned::wire_key_value(
                basisdb_mvcc::KeyValue { key: event.key, mod_revision: event.revision, record },
                false,
            ),
        ),
        None => (
            EventType::EVENT_TYPE_DELETE,
            WireKeyValue { key: event.key, mod_revision: event.revision, ..Default::default() },
        ),
    };
    WireEvent { r#type: r#type.into(), kv: kv.into(), ..Default::default() }
}
