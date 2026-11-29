//! Interactive follow connection. A bounded reader task keeps SSE decoding
//! intact while the TUI returns to its command loop between messages.
use super::*;
use crate::chat::follow_stream::SessionFollowStream;
use anyhow::ensure;
use api::{SessionDraftChange, SessionDraftItemView, SessionDraftKey, SessionFollowUpdate};
use tokio::sync::mpsc;

/// Wait before reconnecting a connection that ended or broke.
const RECONNECT_DELAY: Duration = Duration::from_secs(5);
/// Longest wait for a frame before the TUI returns to its command loop.
const FRAME_POLL: Duration = Duration::from_millis(250);

struct Connection {
    updates: mpsc::Receiver<SessionFollowUpdate>,
    reader: JoinHandle<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Connection {
    fn start(client: Arc<HttpAgentApi>, id: String, cursor: u64) -> Self {
        let (sender, updates) = mpsc::channel(1);
        let reader = tokio::spawn(async move {
            let Ok(mut stream) = SessionFollowStream::open(&client, &id, cursor).await else {
                return;
            };
            while let Ok(Some(update)) = stream.next(&client, &id).await {
                if sender.send(update).await.is_err() {
                    break;
                }
            }
        });
        Self { updates, reader }
    }
}

#[derive(Default)]
pub(crate) struct InteractiveFollow {
    session: String,
    connection: Option<Connection>,
    retry_after: Option<Instant>,
    state: FollowState,
    /// Draft changes not yet shown because the driver had already rendered later events.
    drafts_changed: bool,
}

impl InteractiveFollow {
    pub(crate) async fn step(
        &mut self,
        driver: &mut ChatSessionDriver,
        following: bool,
        emit: &mut impl FnMut(ChatEvent),
    ) -> Result<FollowProgress> {
        if self.session != driver.session_id {
            *self = Self {
                session: driver.session_id.clone(),
                ..Self::default()
            };
        }
        if self.connection.is_none() && self.retry_after.is_none_or(|t| t <= Instant::now()) {
            let cursor = driver.event_cursor.map_or(0, |c| c.seq);
            self.state = FollowState::new(cursor);
            self.drafts_changed = false;
            self.connection = Some(Connection::start(
                Arc::clone(&driver.api),
                driver.session_id.clone(),
                cursor,
            ));
        }
        let mut activity = false;
        if let Some(connection) = &mut self.connection {
            if let Ok(received) = tokio::time::timeout(FRAME_POLL, connection.updates.recv()).await
            {
                let applied = match received {
                    Some(update) => self.apply_update(driver, update, emit).await?,
                    None => false,
                };
                if applied {
                    activity = true;
                } else {
                    self.connection = None;
                    self.retry_after = Some(Instant::now() + RECONNECT_DELAY);
                    self.state = FollowState::default();
                    emit(ChatEvent::LiveDrafts { items: vec![] });
                }
            }
            activity |= driver.collect_finished_run_into(emit).await?;
        } else if following {
            return driver
                .follow_once(Some(FRAME_POLL.as_millis() as u64), emit)
                .await;
        } else {
            tokio::time::sleep(FRAME_POLL).await;
        }
        Ok(FollowProgress {
            activity,
            quiescent: driver.is_quiescent(),
        })
    }

    /// Apply one update. `false` asks for a new connection.
    async fn apply_update(
        &mut self,
        driver: &mut ChatSessionDriver,
        update: SessionFollowUpdate,
        emit: &mut impl FnMut(ChatEvent),
    ) -> Result<bool> {
        if self.state.apply(&update).is_err() {
            return Ok(false);
        }
        self.drafts_changed |= !update.drafts.is_empty();
        // Other driver reads can render events before this connection delivers them.
        let mut refresh = false;
        for event in &update.events {
            let cursor = driver.event_cursor.map_or(0, |c| c.seq);
            if event.cursor.seq <= cursor {
                continue;
            }
            if event.cursor.seq != cursor + 1 {
                return Ok(false);
            }
            refresh |= event_needs_snapshot(&event.kind)
                || matches!(event.kind, SessionEventKindView::RunAccepted { .. });
            driver.observe_agent_entries(event);
            for chat in driver.chat_events_from_session_event(event) {
                emit(chat);
            }
            driver.event_cursor = Some(event.cursor);
        }
        // Drafts hold at the frame's cursor; show them once the transcript is there too.
        if self.drafts_changed && update.through.seq >= driver.event_cursor.map_or(0, |c| c.seq) {
            self.drafts_changed = false;
            emit(ChatEvent::LiveDrafts {
                items: self.state.drafts.clone(),
            });
        }
        if refresh {
            for chat in driver.refresh_snapshot().await? {
                emit(chat);
            }
        }
        Ok(true)
    }
}

/// One connection's durable cursor and live drafts in display order.
#[derive(Debug, Default)]
struct FollowState {
    cursor: u64,
    drafts: Vec<SessionDraftItemView>,
}

impl FollowState {
    fn new(cursor: u64) -> Self {
        Self {
            cursor,
            drafts: Vec::new(),
        }
    }

    /// Apply the update's events and then its draft changes. An update that does not
    /// continue this connection leaves the state unusable; reconnect.
    fn apply(&mut self, update: &SessionFollowUpdate) -> Result<()> {
        ensure!(
            update.through.seq.checked_sub(self.cursor) == Some(update.events.len() as u64)
                && update
                    .events
                    .iter()
                    .zip(self.cursor + 1..)
                    .all(|(event, seq)| event.cursor.seq == seq),
            "session follow cursor gap"
        );
        self.cursor = update.through.seq;
        for change in &update.drafts {
            match change {
                SessionDraftChange::Put { item } => match self.position(&item.key) {
                    Some(index) => self.drafts[index] = item.clone(),
                    None => self.drafts.push(item.clone()),
                },
                SessionDraftChange::Append { key, text } => {
                    let index = self
                        .position(key)
                        .ok_or_else(|| anyhow!("session follow appended to an unknown draft"))?;
                    self.drafts[index].text.push_str(text);
                }
                SessionDraftChange::Remove { key } => {
                    let index = self
                        .position(key)
                        .ok_or_else(|| anyhow!("session follow removed an unknown draft"))?;
                    self.drafts.remove(index);
                }
            }
        }
        Ok(())
    }

    fn position(&self, key: &SessionDraftKey) -> Option<usize> {
        self.drafts.iter().position(|item| &item.key == key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::{EventCursor, SessionDraftKind};

    fn key(item: &str) -> SessionDraftKey {
        SessionDraftKey {
            run_id: "run_1".into(),
            turn_id: None,
            item_id: item.into(),
            generation: "instance".into(),
        }
    }

    fn put(item: &str, text: &str) -> SessionDraftChange {
        SessionDraftChange::Put {
            item: SessionDraftItemView {
                key: key(item),
                kind: SessionDraftKind::Assistant,
                call_id: None,
                text: text.into(),
            },
        }
    }

    fn update(
        events: &[u64],
        through: u64,
        drafts: Vec<SessionDraftChange>,
    ) -> SessionFollowUpdate {
        SessionFollowUpdate {
            events: events
                .iter()
                .map(|&seq| SessionEventView {
                    cursor: EventCursor { seq },
                    session_id: "session".into(),
                    observed_at_ms: seq,
                    joins: Default::default(),
                    kind: SessionEventKindView::SessionClosed,
                })
                .collect(),
            through: EventCursor { seq: through },
            drafts,
        }
    }

    #[test]
    fn appends_extend_text_and_a_committing_frame_removes_its_draft() {
        let mut state = FollowState::new(3);
        state
            .apply(&update(&[], 3, vec![put("reply", "é"), put("other", "x")]))
            .unwrap();
        state
            .apply(&update(
                &[],
                3,
                vec![
                    SessionDraftChange::Append {
                        key: key("reply"),
                        text: "🙂".into(),
                    },
                    put("other", "y"),
                ],
            ))
            .unwrap();
        let texts: Vec<_> = state.drafts.iter().map(|d| d.text.as_str()).collect();
        assert_eq!(texts, ["é🙂", "y"]);
        state
            .apply(&update(
                &[4],
                4,
                vec![SessionDraftChange::Remove { key: key("reply") }],
            ))
            .unwrap();
        assert_eq!(state.cursor, 4);
        assert_eq!(state.drafts.len(), 1);
    }

    #[test]
    fn gaps_and_changes_to_unknown_drafts_are_rejected() {
        let mut state = FollowState::new(3);
        assert!(state.apply(&update(&[5], 5, vec![])).is_err());
        assert!(state.apply(&update(&[], 4, vec![])).is_err());
        let mut state = FollowState::new(3);
        assert!(
            state
                .apply(&update(
                    &[],
                    3,
                    vec![SessionDraftChange::Remove { key: key("gone") }]
                ))
                .is_err()
        );
    }
}
