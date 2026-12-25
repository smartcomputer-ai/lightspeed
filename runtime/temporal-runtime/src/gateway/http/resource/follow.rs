//! Session-specific SSE. Invalidation hints are coalesced while backpressure parks the reader.
//! Each frame is consistent at its cursor: the draft changes sent with an event page come
//! from a snapshot taken at that page's last event. A page that stops short of the snapshot
//! head removes every draft instead, so a committed item never stays live as a draft.
use std::{convert::Infallible, io, sync::Arc, time::Duration};

use api::{
    AgentApiError, EventCursor, SessionDraftChange, SessionEventView,
    SessionFollowNotification as Frame, SessionFollowParams, SessionFollowRead,
    SessionFollowUpdate,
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
use drafts::{Captured, Plan, Window, clear, snapshot};
const PAGE_SIZE: usize = 32;
// Leave room for the event name, SSE framing, and the enclosing JSON object.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024 - 1024;
const COALESCE: Duration = Duration::from_millis(75);
const REPAIR: Duration = Duration::from_secs(5);
const LIFETIME: Duration = Duration::from_secs(15 * 60);
const KEEP_ALIVE: Duration = Duration::from_secs(15);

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
    if cursor > target.head {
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
        published: Vec::new(),
        opened: false,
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
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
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
    /// The snapshot this connection is converging on, until it has been sent completely.
    target: Option<Captured>,
    /// What the client holds for each live item.
    published: Vec<Window>,
    /// Every connection sends at least one frame, which establishes its draft state.
    opened: bool,
    events_wake: watch::Receiver<u64>,
    drafts_wake: watch::Receiver<u64>,
    _permit: Permit,
}

impl Feed {
    async fn next(&mut self) -> Result<Frame, AgentApiError> {
        loop {
            if let Some(target) = &self.target {
                if self.cursor > target.head {
                    return Err(AgentApiError::internal("session follow cursor regressed"));
                }
                // Draft changes only accompany a page that can reach the snapshot head.
                let plan = if target.head - self.cursor <= PAGE_SIZE as u64 {
                    match target
                        .plan(self.store.as_ref(), &self.session, &self.published)
                        .await?
                    {
                        Some(plan) => Some(plan),
                        None => {
                            self.recapture().await?;
                            continue;
                        }
                    }
                } else {
                    None
                };
                if self.cursor < target.head {
                    let removals = clear(&self.published);
                    let reserve = byte_count(&removals)?.max(match &plan {
                        Some(plan) => byte_count(&plan.changes)?,
                        None => 0,
                    });
                    let page = event_page(
                        self.store.as_ref(),
                        self.store.as_ref(),
                        self.engine,
                        &self.session,
                        self.cursor,
                        target.head,
                        MAX_FRAME_BYTES.saturating_sub(reserve),
                    )
                    .await?;
                    let through = match &page {
                        Page::Events(_, through) => *through,
                        Page::Oversize => self.cursor + 1,
                    };
                    let drafts = match plan {
                        Some(plan) if through == target.head => self.publish(plan),
                        _ => {
                            self.published.clear();
                            removals
                        }
                    };
                    let after = EventCursor { seq: self.cursor };
                    self.cursor = through;
                    self.opened = true;
                    return Ok(match page {
                        Page::Events(events, through) => Frame::Update(SessionFollowUpdate {
                            events,
                            through: EventCursor { seq: through },
                            drafts,
                        }),
                        Page::Oversize => Frame::Read(SessionFollowRead { after, drafts }),
                    });
                }
                let plan = plan.expect("a caught-up connection plans its drafts");
                let drafts = self.publish(plan);
                if !drafts.is_empty() || !self.opened {
                    self.opened = true;
                    return Ok(Frame::Update(SessionFollowUpdate {
                        events: vec![],
                        through: EventCursor { seq: self.cursor },
                        drafts,
                    }));
                }
                continue;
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
            self.recapture().await?;
        }
    }

    async fn recapture(&mut self) -> Result<(), AgentApiError> {
        self.target = Some(snapshot(self.store.as_ref(), &self.session).await?);
        Ok(())
    }

    /// Record what the client holds after `plan`, and stop converging once it is complete.
    fn publish(&mut self, plan: Plan) -> Vec<SessionDraftChange> {
        self.published = plan.published;
        if plan.complete {
            self.target = None;
        }
        plan.changes
    }
}

enum Page {
    Events(Vec<SessionEventView>, u64),
    /// The next event alone exceeds the budget.
    Oversize,
}

fn byte_count(value: &impl serde::Serialize) -> Result<usize, AgentApiError> {
    let mut bytes = ByteCount(0);
    serde_json::to_writer(&mut bytes, value)
        .map_err(|err| AgentApiError::internal(err.to_string()))?;
    Ok(bytes.0)
}

async fn event_page(
    sessions: &dyn SessionStore,
    blobs: &dyn BlobStore,
    engine: SessionEngine,
    session: &SessionId,
    after: u64,
    through: u64,
    budget: usize,
) -> Result<Page, AgentApiError> {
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
        let bytes = byte_count(&event)? + 1;
        if bytes > budget - size {
            if events.is_empty() {
                return Ok(Page::Oversize);
            }
            break;
        }
        size += bytes;
        seq += 1;
        events.push(event);
    }
    if events.is_empty() {
        return Err(AgentApiError::internal(
            "session follow received an incomplete event range",
        ));
    }
    Ok(Page::Events(events, seq))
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
                display_name_source: None,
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
        let Page::Events(events, through) = page(0, MAX_FRAME_BYTES).await.unwrap() else {
            panic!("first durable page")
        };
        assert_eq!(events.len(), PAGE_SIZE);
        assert_eq!(through, PAGE_SIZE as u64);
        assert!(matches!(page(through, 1).await.unwrap(), Page::Oversize));
        let Page::Events(events, through) = page(33, MAX_FRAME_BYTES).await.unwrap() else {
            panic!("last durable page")
        };
        assert_eq!(events[0].cursor.seq, 34);
        assert_eq!(events.last().unwrap().cursor.seq, 39);
        assert_eq!(through, 39);
    }
}
