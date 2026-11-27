//! Session-specific SSE. Invalidation hints are coalesced while backpressure parks the reader.
//! The captured head fences every event page sent before the matching draft snapshot.
use std::{convert::Infallible, io, sync::Arc, time::Duration};

use api::{
    AgentApiError, EventCursor, SessionFollowNotification as Frame, SessionFollowParams,
    SessionFollowSnapshot,
};
use api_projection::{map_session_store_error, project_stored_entry};
use axum::response::{
    IntoResponse, Response, Sse,
    sse::{Event, KeepAlive},
};
use harness::{
    EventSeq, SessionId,
    storage::{BlobStore, ReadSessionEventRange, SessionEngine, SessionStore},
};
use store_pg::{PgStore, changes::ChangeKind};
use tokio::{sync::watch, time::Instant};

use crate::gateway::watch::Permit;

mod drafts;
use drafts::{Captured, draft_update, preserves_order, snapshot};
const PAGE_SIZE: usize = 32;
// Leave room for the event name, SSE framing, and the enclosing JSON object.
const MAX_EVENTS_BYTES: usize = 16 * 1024 * 1024 - 1024;
const COALESCE: Duration = Duration::from_millis(75);
const REPAIR: Duration = Duration::from_secs(5);
const LIFETIME: Duration = Duration::from_secs(15 * 60);

pub(super) async fn open(
    store: Arc<PgStore>,
    params: SessionFollowParams,
    permit: Permit,
) -> Result<Response, AgentApiError> {
    let session = SessionId::try_new(params.session_id)
        .map_err(|err| AgentApiError::invalid_request(format!("invalid session id: {err}")))?;
    let universe = store.config().universe_id;
    let events_wake = store
        .changes()
        .subscribe(universe, ChangeKind::Session, session.as_str());
    let drafts_wake =
        store
            .changes()
            .subscribe(universe, ChangeKind::SessionDraft, session.as_str());
    let record = store
        .load_session(&session)
        .await
        .map_err(map_session_store_error)?
        .ok_or_else(|| AgentApiError::not_found(format!("session not found: {session}")))?;
    let target = snapshot(store.as_ref(), &session).await?;
    let cursor = params.after.unwrap_or(0);
    if cursor > target.view.head.seq {
        return Err(AgentApiError::invalid_request(
            "after exceeds the session head",
        ));
    }
    let feed = Feed {
        store,
        session,
        engine: record.engine,
        cursor,
        target: Some(target),
        published: None,
        events_wake,
        drafts_wake,
        _permit: permit,
    };
    let deadline = Instant::now() + LIFETIME;
    let stream = futures_util::stream::unfold(Some(feed), move |state| async move {
        let mut feed = state?;
        let next = tokio::time::timeout_at(deadline, feed.next()).await;
        let (event, state) = match next {
            Ok(Ok(frame)) => (sse(frame), Some(feed)),
            result => {
                if let Ok(Err(error)) = result {
                    tracing::warn!(%error, session=%feed.session, "session follow interrupted");
                }
                (
                    Event::default().event("session/follow/end").data("{}"),
                    None,
                )
            }
        };
        Some((Ok::<_, Infallible>(event), state))
    });
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response();
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().expect("static header"));
    response
        .headers_mut()
        .insert("x-accel-buffering", "no".parse().expect("static header"));
    Ok(response)
}

fn sse(frame: Frame) -> Event {
    #[derive(serde::Deserialize)]
    struct Envelope<'a> {
        method: &'a str,
        #[serde(borrow)]
        params: &'a serde_json::value::RawValue,
    }
    let json = serde_json::to_vec(&frame).expect("follow frame serializes");
    let event: Envelope =
        serde_json::from_slice(&json).expect("follow frame has method and params");
    Event::default()
        .event(event.method)
        .data(event.params.get())
}

struct Feed {
    store: Arc<PgStore>,
    session: SessionId,
    engine: SessionEngine,
    cursor: u64,
    target: Option<Captured>,
    published: Option<SessionFollowSnapshot>,
    events_wake: watch::Receiver<u64>,
    drafts_wake: watch::Receiver<u64>,
    _permit: Permit,
}

impl Feed {
    async fn next(&mut self) -> Result<Frame, AgentApiError> {
        loop {
            if let Some(target) = &self.target {
                if self.cursor > target.view.head.seq
                    || self
                        .published
                        .as_ref()
                        .is_some_and(|prior| prior.revision > target.view.revision)
                {
                    return Err(AgentApiError::internal(
                        "session follow cursor or revision regressed",
                    ));
                }
                if self.cursor < target.view.head.seq {
                    let page = event_page(
                        self.store.as_ref(),
                        self.store.as_ref(),
                        self.engine,
                        &self.session,
                        self.cursor,
                        target.view.head.seq,
                        MAX_EVENTS_BYTES,
                    )
                    .await?;
                    self.cursor = match &page {
                        Frame::Events { through, .. } | Frame::Read { through, .. } => through.seq,
                        _ => unreachable!("event page advances the durable cursor"),
                    };
                    return Ok(page);
                }
                let prior = self
                    .published
                    .as_ref()
                    .filter(|old| preserves_order(old, &target.view));
                let Some((page, complete)) = target
                    .visible_page(self.store.as_ref(), &self.session, prior)
                    .await?
                else {
                    self.published = None;
                    self.target = Some(snapshot(self.store.as_ref(), &self.session).await?);
                    continue;
                };
                let frame = prior.map_or_else(
                    || Some(Frame::Snapshot(page.clone())),
                    |old| draft_update(old, &page),
                );
                self.published = Some(page);
                if complete {
                    self.target = None;
                }
                if let Some(frame) = frame {
                    return Ok(frame);
                }
                if !complete {
                    continue;
                }
            }

            // Consume hints before reading, so a concurrent update wakes the next refresh.
            tokio::select! {
                _ = self.events_wake.changed() => {},
                _ = self.drafts_wake.changed() => {},
                _ = tokio::time::sleep(REPAIR) => {},
            }
            tokio::time::sleep(COALESCE).await;
            self.events_wake.borrow_and_update();
            self.drafts_wake.borrow_and_update();
            self.target = Some(snapshot(self.store.as_ref(), &self.session).await?);
        }
    }
}

async fn event_page(
    sessions: &dyn SessionStore,
    blobs: &dyn BlobStore,
    engine: SessionEngine,
    session: &SessionId,
    after: u64,
    through: u64,
    budget: usize,
) -> Result<Frame, AgentApiError> {
    let page = sessions
        .read_range(ReadSessionEventRange {
            session_id: session.clone(),
            after: EventSeq::new(after),
            through: EventSeq::new(through),
            limit: PAGE_SIZE,
        })
        .await
        .map_err(map_session_store_error)?;
    let mut events = Vec::with_capacity(page.entries.len());
    let mut size = 0;
    let mut seq = after;
    for entry in &page.entries {
        if entry.position.seq.as_u64() != seq + 1 || entry.position.seq.as_u64() > through {
            return Err(AgentApiError::internal(
                "session follow received a nonconsecutive event",
            ));
        }
        let event = project_stored_entry(blobs, engine, session, entry).await?;
        // Some historical events contain full messages. Count their serialized bytes without
        // allocating another full copy just to decide whether the event fits a frame.
        let mut bytes = ByteCount(1);
        serde_json::to_writer(&mut bytes, &event)
            .map_err(|err| AgentApiError::internal(err.to_string()))?;
        if bytes.0 > budget - size {
            if events.is_empty() {
                return Ok(Frame::Read {
                    after: EventCursor { seq },
                    through: EventCursor { seq: seq + 1 },
                });
            }
            break;
        }
        size += bytes.0;
        seq += 1;
        events.push(event);
    }
    if events.is_empty() {
        return Err(AgentApiError::internal(
            "session follow received an incomplete event range",
        ));
    }
    Ok(Frame::Events {
        events,
        through: EventCursor { seq },
    })
}

struct ByteCount(usize);

impl io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::{
        CoreAgentCodec, CoreAgentEvent, CoreAgentJoins, CoreAgentLifecycleEvent,
        UncommittedCoreAgentEvent,
        storage::{AppendSessionEvents, CreateSession, InMemoryBlobStore, InMemorySessionStore},
    };

    #[tokio::test(flavor = "current_thread")]
    async fn durable_pages_stop_at_the_snapshot_fence_and_reference_an_oversize_event() {
        let sessions = InMemorySessionStore::new();
        let blobs = InMemoryBlobStore::new();
        let session = SessionId::new("follow");
        sessions
            .create_session(CreateSession {
                session_id: session.clone(),
                display_name: None,
                metadata: Default::default(),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 0,
            })
            .await
            .unwrap();
        let event = CoreAgentCodec
            .encode_uncommitted(&UncommittedCoreAgentEvent {
                observed_at_ms: 1,
                joins: CoreAgentJoins::default(),
                event: CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::Closed),
            })
            .unwrap();
        sessions
            .append(AppendSessionEvents {
                session_id: session.clone(),
                expected_head: None,
                events: vec![event; 40],
            })
            .await
            .unwrap();
        let page = |after, budget| {
            event_page(
                &sessions,
                &blobs,
                SessionEngine::Core,
                &session,
                after,
                39,
                budget,
            )
        };
        let Frame::Events { events, through } = page(0, MAX_EVENTS_BYTES).await.unwrap() else {
            panic!("first durable page")
        };
        assert_eq!(events.len(), PAGE_SIZE);
        assert_eq!(through.seq, PAGE_SIZE as u64);
        assert_eq!(
            page(through.seq, 1).await.unwrap(),
            Frame::Read {
                after: through,
                through: EventCursor { seq: 33 }
            }
        );
        let Frame::Events { events, through } = page(33, MAX_EVENTS_BYTES).await.unwrap() else {
            panic!("last durable page")
        };
        assert_eq!(events[0].cursor.seq, 34);
        assert_eq!(events.last().unwrap().cursor.seq, 39);
        assert_eq!(through.seq, 39);
    }
}
