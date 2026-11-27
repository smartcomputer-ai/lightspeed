//! Interactive follow connection. A bounded reader task keeps SSE decoding
//! intact while the TUI returns to its command loop between messages.
use super::*;
use crate::chat::follow_stream::SessionFollowStream;
use anyhow::ensure;
use api::{SessionDraftChange, SessionDraftItemView, SessionFollowNotification as Frame};
use tokio::sync::mpsc;

struct Connection {
    frames: mpsc::Receiver<Frame>,
    reader: JoinHandle<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Connection {
    fn start(driver: &ChatSessionDriver) -> Self {
        let client = Arc::clone(&driver.api);
        let id = driver.session_id.clone();
        let cursor = driver.event_cursor.map_or(0, |c| c.seq);
        let (sender, frames) = mpsc::channel(1);
        let reader = tokio::spawn(async move {
            let Ok(mut stream) = SessionFollowStream::open(&client, &id, cursor).await else {
                return;
            };
            while let Ok(Some(frame)) = stream.next(&client, &id).await {
                if sender.send(frame).await.is_err() {
                    break;
                }
            }
        });
        Self { frames, reader }
    }
}

#[derive(Default)]
pub(crate) struct InteractiveFollow {
    session: String,
    connection: Option<Connection>,
    retry_after: Option<Instant>,
    drafts: Drafts,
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
            self.connection = Some(Connection::start(driver));
        }
        let mut activity = false;
        if let Some(connection) = &mut self.connection {
            let received =
                tokio::time::timeout(Duration::from_millis(250), connection.frames.recv()).await;
            if let Ok(notification) = received {
                let applied = match notification {
                    Some(frame) => self.apply_frame(driver, frame, emit).await?,
                    None => false,
                };
                if applied {
                    activity = true;
                } else {
                    self.connection = None;
                    self.retry_after = Some(Instant::now() + Duration::from_secs(5));
                    self.drafts = Drafts::default();
                    emit(ChatEvent::LiveDrafts { items: vec![] });
                }
            }
            activity |= driver.collect_finished_run_into(emit).await?;
        } else if following {
            return driver.follow_once(Some(250), emit).await;
        } else {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(FollowProgress {
            activity,
            quiescent: driver.is_quiescent(),
        })
    }

    async fn apply_frame(
        &mut self,
        driver: &mut ChatSessionDriver,
        frame: Frame,
        emit: &mut impl FnMut(ChatEvent),
    ) -> Result<bool> {
        let cursor = driver.event_cursor.map_or(0, |c| c.seq);
        match frame {
            Frame::Events { events, through } => {
                let mut refresh = false;
                for event in events.iter().filter(|e| e.cursor.seq > cursor) {
                    if event.cursor.seq
                        != driver.event_cursor.map_or(1, |c| c.seq.saturating_add(1))
                    {
                        return Ok(false);
                    }
                    refresh |= event_needs_snapshot(&event.kind)
                        || matches!(event.kind, SessionEventKindView::RunAccepted { .. });
                    driver.observe_external_item(event).await;
                    for update in driver.chat_events_from_session_event(event) {
                        emit(update);
                    }
                    driver.event_cursor = Some(event.cursor);
                    let mut removed = Vec::new();
                    self.drafts.items.retain(|item| {
                        let sealed = retires_item(event, &item.key);
                        if sealed {
                            removed.push(SessionDraftChange::Remove {
                                key: item.key.clone(),
                            });
                        }
                        !sealed
                    });
                    if !removed.is_empty() {
                        emit(ChatEvent::LiveDraftChanges { changes: removed });
                    }
                }
                if through.seq > driver.event_cursor.map_or(0, |c| c.seq) {
                    return Ok(false);
                }
                if refresh {
                    for update in driver.refresh_snapshot().await? {
                        emit(update);
                    }
                }
            }
            Frame::Snapshot(snapshot) => {
                if snapshot.head.seq < cursor {
                    return Ok(true);
                }
                if snapshot.head.seq != cursor {
                    return Ok(false);
                }
                self.drafts.revision = Some(snapshot.revision);
                self.drafts.items = snapshot.items.iter().map(DraftRange::from).collect();
                emit(ChatEvent::LiveDrafts {
                    items: snapshot.items,
                });
            }
            Frame::Delta {
                head,
                from_revision,
                revision,
                changes,
            } => {
                if head.seq < cursor {
                    return Ok(true);
                }
                if head.seq != cursor
                    || self
                        .drafts
                        .apply(from_revision, revision, &changes)
                        .is_err()
                {
                    return Ok(false);
                }
                emit(ChatEvent::LiveDraftChanges { changes });
            }
            Frame::Read { .. } => return Ok(false),
        }
        Ok(true)
    }
}

fn retires_item(event: &SessionEventView, key: &api::SessionDraftKey) -> bool {
    match &event.kind {
        SessionEventKindView::ExternalTranscriptItemCommitted { item } => {
            event.joins.run_id.as_ref() == Some(&key.run_id) && item.item_id == key.item_id
        }
        SessionEventKindView::TurnGenerationCompleted {
            run_id, turn_id, ..
        }
        | SessionEventKindView::TurnCancelled { run_id, turn_id } => {
            &key.run_id == run_id && key.turn_id.as_ref() == Some(turn_id)
        }
        SessionEventKindView::RunCompleted { run_id, .. }
        | SessionEventKindView::RunCancelled { run_id, .. }
        | SessionEventKindView::RunFailed { run_id, .. } => &key.run_id == run_id,
        _ => false,
    }
}

struct DraftRange {
    key: api::SessionDraftKey,
    start_offset: u64,
    end_offset: u64,
}

impl From<&SessionDraftItemView> for DraftRange {
    fn from(item: &SessionDraftItemView) -> Self {
        Self {
            key: item.key.clone(),
            start_offset: item.start_offset,
            end_offset: item.end_offset,
        }
    }
}

#[derive(Default)]
struct Drafts {
    revision: Option<u64>,
    items: Vec<DraftRange>,
}
impl Drafts {
    fn apply(&mut self, from: u64, to: u64, changes: &[SessionDraftChange]) -> Result<()> {
        ensure!(
            self.revision == Some(from)
                && (to > from
                    || (to == from
                        && !changes.is_empty()
                        && changes
                            .iter()
                            .all(|change| matches!(change, SessionDraftChange::Append { .. })))),
            "draft revision gap"
        );
        for change in changes {
            match change {
                SessionDraftChange::Put { item } => {
                    ensure!(
                        item.start_offset.checked_add(item.text.len() as u64)
                            == Some(item.end_offset),
                        "draft byte range mismatch"
                    );
                    if let Some(old) = self.items.iter_mut().find(|d| d.key == item.key) {
                        *old = item.into();
                    } else {
                        self.items.push(item.into());
                    }
                }
                SessionDraftChange::Remove { key } => self.items.retain(|d| &d.key != key),
                SessionDraftChange::Append {
                    key,
                    from_offset,
                    text,
                    start_offset,
                    end_offset,
                } => {
                    let old = self
                        .items
                        .iter_mut()
                        .find(|d| &d.key == key)
                        .ok_or_else(|| anyhow!("unknown draft"))?;
                    ensure!(
                        old.end_offset == *from_offset
                            && *start_offset >= old.start_offset
                            && start_offset <= end_offset
                            && from_offset.checked_add(text.len() as u64) == Some(*end_offset),
                        "draft append range mismatch"
                    );
                    old.start_offset = *start_offset;
                    old.end_offset = *end_offset;
                }
            }
        }
        self.revision = Some(to);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::{SessionDraftKey, SessionDraftKind};

    fn assistant(text: &str) -> SessionDraftItemView {
        SessionDraftItemView {
            key: SessionDraftKey {
                run_id: "run_1".into(),
                turn_id: None,
                item_id: "item".into(),
                generation: "instance".into(),
            },
            kind: SessionDraftKind::Assistant,
            text: text.into(),
            start_offset: 0,
            end_offset: text.len() as u64,
        }
    }

    #[test]
    fn successive_updates_trim_utf8_and_remove_the_provisional_item() {
        let item = assistant("éx");
        let mut state = Drafts {
            revision: Some(10),
            items: vec![(&item).into()],
        };
        state
            .apply(
                10,
                10,
                &[SessionDraftChange::Append {
                    key: item.key.clone(),
                    from_offset: 3,
                    start_offset: 2,
                    end_offset: 7,
                    text: "🙂".into(),
                }],
            )
            .unwrap();
        assert_eq!(state.items[0].end_offset, 7);
        assert_eq!(state.items[0].start_offset, 2);
        assert!(state.apply(11, 13, &[]).is_err());
        state
            .apply(10, 14, &[SessionDraftChange::Remove { key: item.key }])
            .unwrap();
        assert!(state.items.is_empty());
    }
}
