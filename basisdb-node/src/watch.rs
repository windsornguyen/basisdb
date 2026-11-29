//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Watch: replay a range's history from the store, then follow what the
//! applier publishes.
//!
//! A watcher subscribes and replays under one state read lock, and the
//! applier publishes under the write lock, so the channel holds exactly the
//! entries the replay has not seen. A watcher that falls more than
//! `CHANGES_BUFFER` entries behind is ended, naming the last revision it
//! received, and resumes from the next one.

use std::ops::RangeBounds;
use std::sync::Arc;

use basisdb_mvcc::{Event, KeyRange, Version};
use basisdb_proto::generated::basisdb::kv::v1::{
    Event as WireEvent, KeyValue as WireKeyValue, WatchRequest, WatchResponse, event::EventType,
};
use connectrpc::{ConnectError, ServiceStream};
use futures_util::stream::{self, StreamExt};
use tokio::sync::broadcast::{self, Receiver, error::RecvError};

use crate::command::version_error;
use crate::service::KvApi;
use crate::v1::value_bytes;
use crate::versioned::key_range;

/// Applied entries a watcher may trail the applier by.
const CHANGES_BUFFER: usize = 4096;

/// What one applied entry wrote, every event at the entry's revision.
type Changed = Arc<Vec<Event>>;

/// The applier's feed of writes. Installing a snapshot replaces the state
/// and drops this sender, which ends every watch that followed the old state.
pub(crate) struct Changes(broadcast::Sender<Changed>);

impl Default for Changes {
    fn default() -> Self {
        Self(broadcast::channel(CHANGES_BUFFER).0)
    }
}

impl Changes {
    pub(crate) fn publish(&self, events: Vec<Event>) {
        if events.is_empty() {
            return;
        }
        // An error only means that no one is watching.
        let _ = self.0.send(Arc::new(events));
    }
}

/// A watch past its replay: the channel it follows, its range, and the
/// last revision it has passed.
struct Following {
    changes: Receiver<Changed>,
    keys: KeyRange,
    last: Version,
}

impl KvApi {
    pub(crate) async fn watch_from(
        &self,
        request: WatchRequest,
    ) -> Result<ServiceStream<WatchResponse>, ConnectError> {
        let keys = key_range(&request.key, &request.range_end)?;
        let state = self.state.read().await;
        let changes = state.changes.0.subscribe();
        let applied = state.store.applied();
        let start = match request.start_revision {
            0 => applied + 1,
            start => start,
        };
        let replay = state.store.events_since(&keys, start).map_err(version_error)?;
        drop(state);
        let replayed = by_revision(replay).into_iter().map(|events| response(&events));
        let following = Following { changes, keys, last: applied.max(start - 1) };
        let live = stream::unfold(Some(following), |following| async move {
            let mut following = following?;
            let next = following.next().await;
            let more = next.is_ok().then_some(following);
            Some((next, more))
        });
        Ok(Box::pin(stream::iter(replayed).chain(live)))
    }
}

impl Following {
    /// The next entry that wrote into the range, or why the watch ends.
    async fn next(&mut self) -> Result<WatchResponse, ConnectError> {
        loop {
            let changed = match self.changes.recv().await {
                Ok(changed) => changed,
                Err(RecvError::Lagged(_)) => {
                    return Err(ConnectError::resource_exhausted(format!(
                        "watch fell behind at revision {}",
                        self.last
                    )));
                }
                Err(RecvError::Closed) => {
                    return Err(ConnectError::unavailable(format!(
                        "watch ended at revision {}: the node installed a snapshot",
                        self.last
                    )));
                }
            };
            let Some(revision) = changed.first().map(|event| event.revision) else { continue };
            if revision <= self.last {
                continue;
            }
            self.last = revision;
            let events: Vec<Event> =
                changed.iter().filter(|event| self.keys.contains(&event.key)).cloned().collect();
            if !events.is_empty() {
                return response(&events);
            }
        }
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
fn response(events: &[Event]) -> Result<WatchResponse, ConnectError> {
    let revision = events.last().map_or(0, |event| event.revision);
    let events = events.iter().cloned().map(wire_event).collect::<Result<_, _>>()?;
    Ok(WatchResponse { revision, events, ..Default::default() })
}

fn wire_event(event: Event) -> Result<WireEvent, ConnectError> {
    let (r#type, kv) = match event.record {
        Some(record) => (
            EventType::EVENT_TYPE_PUT,
            WireKeyValue {
                key: event.key,
                value: value_bytes(record.value)?,
                create_revision: record.create_revision,
                mod_revision: event.revision,
                version: record.version,
                ..Default::default()
            },
        ),
        None => (
            EventType::EVENT_TYPE_DELETE,
            WireKeyValue { key: event.key, mod_revision: event.revision, ..Default::default() },
        ),
    };
    Ok(WireEvent { r#type: r#type.into(), kv: kv.into(), ..Default::default() })
}
