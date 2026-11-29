//! Bring one connection's live drafts up to a captured store snapshot. Every client
//! receives each item's text from byte zero, in bounded chunks. The gateway keeps only a
//! bounded window of each item to recognise growth, so its memory per connection stays small.
use std::future::Future;

use api::{
    AgentApiError, SessionDraftChange, SessionDraftItemView, SessionDraftKey, SessionDraftKind,
};
use api_projection::{api_run_id, api_turn_id, map_session_store_error};
use harness::{
    SessionId,
    storage::{
        DraftItemKind, DraftSnapshot, DraftSource, SESSION_DRAFT_SNAPSHOT_BYTES, SessionDraftStore,
    },
};
use store_pg::PgStore;

/// Known text of one item: the bytes in `[start, end)`. A client holding this item has
/// every byte before `end`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Window {
    key: SessionDraftKey,
    kind: SessionDraftKind,
    call_id: Option<String>,
    text: String,
    start: u64,
    end: u64,
}

/// The visible drafts in one consistent store snapshot.
pub(super) struct Captured {
    pub(super) head: u64,
    items: Vec<(Window, DraftSource)>,
}

/// Changes that bring a connection's drafts toward a capture, and what it then holds.
pub(super) struct Plan {
    pub(super) changes: Vec<SessionDraftChange>,
    pub(super) published: Vec<Window>,
    /// Every captured item is sent through its end.
    pub(super) complete: bool,
}

/// Reads draft text that precedes the window retained in a snapshot.
pub(super) trait DraftRanges {
    /// `None` when the item was retired or restarted after the snapshot.
    fn read(
        &self,
        session: &SessionId,
        source: &DraftSource,
        item_id: &str,
        from: u64,
        limit: usize,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, AgentApiError>> + Send;
}

impl DraftRanges for PgStore {
    async fn read(
        &self,
        session: &SessionId,
        source: &DraftSource,
        item_id: &str,
        from: u64,
        limit: usize,
    ) -> Result<Option<Vec<u8>>, AgentApiError> {
        self.read_visible_draft_range(session, source, item_id, from, limit)
            .await
            .map_err(map_session_store_error)
    }
}

pub(super) async fn snapshot(
    store: &dyn SessionDraftStore,
    session: &SessionId,
) -> Result<Captured, AgentApiError> {
    let DraftSnapshot { head, items, .. } = store
        .draft_snapshot(session)
        .await
        .map_err(map_session_store_error)?;
    let mut captured = Vec::with_capacity(items.len());
    for item in items {
        let kind = match item.kind {
            DraftItemKind::Assistant => SessionDraftKind::Assistant,
            DraftItemKind::Reasoning => SessionDraftKind::Reasoning,
            DraftItemKind::Tool => SessionDraftKind::Tool,
            DraftItemKind::Native => continue,
        };
        let source = match item.turn_id {
            Some(turn_id) => DraftSource::Native {
                run_id: item.run_id,
                turn_id,
                attempt: item
                    .generation
                    .parse()
                    .map_err(|_| AgentApiError::internal("invalid provider attempt in draft"))?,
            },
            None => DraftSource::External {
                run_id: item.run_id,
                instance_id: item.generation.clone(),
            },
        };
        // An environment agent's tool draft is named after its call's result item.
        let call_id = match (kind, &source) {
            (SessionDraftKind::Tool, DraftSource::External { .. }) => {
                acp::tool_call_item_id(&item.item_id)
            }
            _ => None,
        };
        captured.push((
            Window {
                key: SessionDraftKey {
                    run_id: api_run_id(harness::RunId::new(item.run_id)),
                    turn_id: item.turn_id.map(harness::TurnId::new).map(api_turn_id),
                    generation: item.generation,
                    item_id: item.item_id,
                },
                kind,
                call_id,
                text: item.text,
                start: item.start_offset,
                end: item.end_offset,
            },
            source,
        ));
    }
    Ok(Captured {
        head: head.map_or(0, |p| p.seq.as_u64()),
        items: captured,
    })
}

impl Captured {
    /// `None` when a draft changed after the capture; capture again.
    pub(super) async fn plan(
        &self,
        ranges: &impl DraftRanges,
        session: &SessionId,
        published: &[Window],
    ) -> Result<Option<Plan>, AgentApiError> {
        let mut changes = Vec::new();
        // A put adds an item at the end. Resend everything when items move or one is
        // inserted ahead of an existing item.
        let prior = if preserves_order(published, &self.items) {
            published
        } else {
            changes.extend(clear(published));
            &[]
        };
        changes.extend(
            prior
                .iter()
                .filter(|old| self.items.iter().all(|(new, _)| new.key != old.key))
                .map(|old| SessionDraftChange::Remove {
                    key: old.key.clone(),
                }),
        );
        let mut next = Vec::with_capacity(self.items.len());
        let mut complete = true;
        for (item, source) in &self.items {
            let growing = prior
                .iter()
                .find(|old| old.key == item.key)
                .filter(|old| continues(old, item));
            let from = growing.map_or(0, |old| old.end);
            let window = if from >= item.start {
                item.clone()
            } else {
                let limit = (item.end - from).min(SESSION_DRAFT_SNAPSHOT_BYTES as u64) as usize;
                let Some(bytes) = ranges
                    .read(session, source, &item.key.item_id, from, limit)
                    .await?
                else {
                    return Ok(None);
                };
                let text = utf8_prefix(bytes)?;
                Window {
                    end: from + text.len() as u64,
                    start: from,
                    text,
                    ..item.clone()
                }
            };
            complete &= window.end == item.end;
            let unsent = window
                .text
                .get(usize::try_from(from - window.start).unwrap_or(usize::MAX)..)
                .ok_or_else(|| AgentApiError::internal("draft offset splits a character"))?;
            match growing {
                Some(_) if unsent.is_empty() => {}
                Some(_) => changes.push(SessionDraftChange::Append {
                    key: item.key.clone(),
                    text: unsent.to_owned(),
                }),
                None => changes.push(SessionDraftChange::Put {
                    item: SessionDraftItemView {
                        key: item.key.clone(),
                        kind: item.kind,
                        call_id: item.call_id.clone(),
                        text: unsent.to_owned(),
                    },
                }),
            }
            next.push(window);
        }
        Ok(Some(Plan {
            changes,
            published: next,
            complete,
        }))
    }
}

/// Remove every item a connection holds.
pub(super) fn clear(published: &[Window]) -> Vec<SessionDraftChange> {
    published
        .iter()
        .map(|old| SessionDraftChange::Remove {
            key: old.key.clone(),
        })
        .collect()
}

fn utf8_prefix(mut bytes: Vec<u8>) -> Result<String, AgentApiError> {
    if let Err(error) = std::str::from_utf8(&bytes) {
        if error.error_len().is_some() || error.valid_up_to() == 0 {
            return Err(AgentApiError::internal("invalid UTF-8 in draft range"));
        }
        bytes.truncate(error.valid_up_to());
    }
    String::from_utf8(bytes).map_err(|_| AgentApiError::internal("invalid UTF-8 in draft range"))
}

fn preserves_order(prior: &[Window], next: &[(Window, DraftSource)]) -> bool {
    let existing = prior
        .iter()
        .filter(|old| next.iter().any(|(new, _)| new.key == old.key));
    let added = next
        .iter()
        .map(|(new, _)| new)
        .filter(|new| prior.iter().all(|old| old.key != new.key));
    existing
        .chain(added)
        .map(|item| &item.key)
        .eq(next.iter().map(|(item, _)| &item.key))
}

/// Whether `new` extends the text a client holds as `old`. Bytes the two windows share
/// must match; a window that grew past the retained snapshot can only be trusted to grow.
fn continues(old: &Window, new: &Window) -> bool {
    if old.kind != new.kind || old.end > new.end {
        return false;
    }
    if old.end < new.start {
        return true;
    }
    let start = old.start.max(new.start);
    let held = usize::try_from(start - old.start)
        .ok()
        .and_then(|from| old.text.as_bytes().get(from..));
    let shared = usize::try_from(start - new.start)
        .ok()
        .zip(usize::try_from(old.end - new.start).ok())
        .and_then(|(from, to)| new.text.as_bytes().get(from..to));
    held.is_some() && held == shared
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Full item texts by item id, as the store would serve ranges of them.
    struct Ranges(HashMap<String, String>);

    impl DraftRanges for Ranges {
        async fn read(
            &self,
            _: &SessionId,
            _: &DraftSource,
            item_id: &str,
            from: u64,
            limit: usize,
        ) -> Result<Option<Vec<u8>>, AgentApiError> {
            Ok(self.0.get(item_id).map(|text| {
                let bytes = text.as_bytes();
                let from = from as usize;
                bytes[from..(from + limit).min(bytes.len())].to_vec()
            }))
        }
    }

    fn key(id: &str) -> SessionDraftKey {
        SessionDraftKey {
            run_id: "run_1".into(),
            turn_id: Some("turn_3".into()),
            generation: "2".into(),
            item_id: id.into(),
        }
    }

    /// The retained tail of `full` from byte `start`.
    fn window(id: &str, full: &str, start: usize) -> Window {
        Window {
            key: key(id),
            kind: SessionDraftKind::Assistant,
            call_id: None,
            text: full[start..].into(),
            start: start as u64,
            end: full.len() as u64,
        }
    }

    fn captured(windows: Vec<Window>) -> Captured {
        let source = DraftSource::Native {
            run_id: 1,
            turn_id: 3,
            attempt: 2,
        };
        Captured {
            head: 4,
            items: windows.into_iter().map(|w| (w, source.clone())).collect(),
        }
    }

    async fn plan(capture: &Captured, ranges: &Ranges, published: &[Window]) -> Plan {
        capture
            .plan(ranges, &SessionId::new("s"), published)
            .await
            .unwrap()
            .expect("captured drafts are still live")
    }

    fn put(id: &str, text: &str) -> SessionDraftChange {
        SessionDraftChange::Put {
            item: SessionDraftItemView {
                key: key(id),
                kind: SessionDraftKind::Assistant,
                call_id: None,
                text: text.into(),
            },
        }
    }

    fn append(id: &str, text: &str) -> SessionDraftChange {
        SessionDraftChange::Append {
            key: key(id),
            text: text.into(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn growing_utf8_tails_send_only_the_new_suffix_and_remove_missing_items() {
        let ranges = Ranges(HashMap::new());
        let published = vec![window("tool", "busy", 0), window("message", "αβγ", 0)];
        let capture = captured(vec![window("message", "αβγ猫", 2)]);
        let next = plan(&capture, &ranges, &published).await;
        assert_eq!(
            next.changes,
            vec![
                SessionDraftChange::Remove { key: key("tool") },
                append("message", "猫"),
            ]
        );
        assert!(next.complete);
        assert_eq!(
            plan(&capture, &ranges, &next.published).await.changes,
            vec![]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replaced_or_reordered_items_are_resent_from_their_first_byte() {
        let ranges = Ranges(HashMap::new());
        let published = vec![window("answer", "old", 0)];
        let mut replacement = window("answer", "new", 0);
        replacement.key.generation = "3".into();
        let next = plan(&captured(vec![replacement.clone()]), &ranges, &published).await;
        assert_eq!(
            next.changes,
            vec![
                SessionDraftChange::Remove { key: key("answer") },
                SessionDraftChange::Put {
                    item: SessionDraftItemView {
                        key: replacement.key.clone(),
                        kind: SessionDraftKind::Assistant,
                        call_id: None,
                        text: "new".into(),
                    },
                },
            ]
        );
        // A tool preview restarted under the same item id is replaced in place.
        let restarted = plan(
            &captured(vec![window("answer", "other", 0)]),
            &ranges,
            &published,
        )
        .await;
        assert_eq!(restarted.changes, vec![put("answer", "other")]);
        let reordered = plan(
            &captured(vec![window("first", "a", 0), window("answer", "old", 0)]),
            &ranges,
            &published,
        )
        .await;
        assert_eq!(
            reordered.changes,
            vec![
                SessionDraftChange::Remove { key: key("answer") },
                put("first", "a"),
                put("answer", "old"),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn long_items_are_sent_from_byte_zero_in_bounded_chunks() {
        let full = "é".repeat(SESSION_DRAFT_SNAPSHOT_BYTES);
        let ranges = Ranges(HashMap::from([("long".to_owned(), full.clone())]));
        let capture = captured(vec![window(
            "long",
            &full,
            full.len() - SESSION_DRAFT_SNAPSHOT_BYTES,
        )]);
        let first = plan(&capture, &ranges, &[]).await;
        let half = &full[..SESSION_DRAFT_SNAPSHOT_BYTES];
        assert_eq!(first.changes, vec![put("long", half)]);
        assert!(!first.complete);
        let second = plan(&capture, &ranges, &first.published).await;
        assert_eq!(
            second.changes,
            vec![append("long", &full[SESSION_DRAFT_SNAPSHOT_BYTES..])]
        );
        assert!(second.complete);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_draft_retired_after_the_capture_asks_for_a_new_capture() {
        let full = "x".repeat(SESSION_DRAFT_SNAPSHOT_BYTES + 1);
        let capture = captured(vec![window("gone", &full, 1)]);
        let result = capture
            .plan(&Ranges(HashMap::new()), &SessionId::new("s"), &[])
            .await
            .unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn maximum_escaped_draft_changes_fit_in_a_follow_frame() {
        use harness::storage::{SESSION_DRAFT_MAX_ITEM_ID_BYTES, SESSION_DRAFT_MAX_ITEMS};
        let text = "\u{1}".repeat(SESSION_DRAFT_SNAPSHOT_BYTES);
        let keys: Vec<_> = (0..SESSION_DRAFT_MAX_ITEMS)
            .map(|index| SessionDraftKey {
                item_id: format!(
                    "{index:04}{}",
                    "\u{1}".repeat(SESSION_DRAFT_MAX_ITEM_ID_BYTES - 4)
                ),
                generation: "x".repeat(environment_protocol::ids::GENERAL_ID_MAX_BYTES as usize),
                run_id: api_run_id(harness::RunId::new(u64::MAX)),
                turn_id: Some(api_turn_id(harness::TurnId::new(u64::MAX))),
            })
            .collect();
        // A reorder removes every held item and puts every captured one.
        let changes: Vec<_> = keys
            .iter()
            .map(|key| SessionDraftChange::Remove { key: key.clone() })
            .chain(keys.iter().map(|key| SessionDraftChange::Put {
                item: SessionDraftItemView {
                    key: key.clone(),
                    kind: SessionDraftKind::Tool,
                    call_id: Some(key.item_id.clone()),
                    text: text.clone(),
                },
            }))
            .collect();
        let frame = api::SessionFollowNotification::Update(api::SessionFollowUpdate {
            events: vec![],
            through: api::EventCursor { seq: u64::MAX },
            drafts: changes,
        });
        let mut count = super::super::ByteCount(0);
        serde_json::to_writer(&mut count, &frame).unwrap();
        assert!(
            count.0 <= super::super::MAX_FRAME_BYTES,
            "draft changes exceed the frame budget"
        );
    }

    #[test]
    fn chunk_boundary_waits_for_complete_utf8() {
        let bytes = "ab猫".as_bytes();
        assert_eq!(utf8_prefix(bytes[..4].to_vec()).unwrap(), "ab");
        assert_eq!(utf8_prefix(bytes[2..].to_vec()).unwrap(), "猫");
    }
}
