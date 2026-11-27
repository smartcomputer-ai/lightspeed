//! Assemble the complete draft text in bounded chunks, starting at each connection's
//! acknowledged byte offset. The comparison windows held by the gateway stay bounded.
use api::{
    AgentApiError, EventCursor, SessionDraftChange, SessionDraftItemView, SessionDraftKey,
    SessionDraftKind, SessionFollowNotification as Frame, SessionFollowSnapshot,
};
use api_projection::{api_run_id, api_turn_id, map_session_store_error};
use harness::{
    SessionId,
    storage::{
        DraftItemKind, DraftSnapshot, DraftSource, SESSION_DRAFT_SNAPSHOT_BYTES, SessionDraftStore,
    },
};
use store_pg::PgStore;

pub(super) struct Captured {
    pub(super) view: SessionFollowSnapshot,
    sources: Vec<DraftSource>,
}

pub(super) async fn snapshot(
    store: &dyn SessionDraftStore,
    session: &SessionId,
) -> Result<Captured, AgentApiError> {
    let DraftSnapshot {
        head,
        revision,
        items,
    } = store
        .draft_snapshot(session)
        .await
        .map_err(map_session_store_error)?;
    let mut sources = Vec::with_capacity(items.len());
    let mut views = Vec::with_capacity(items.len());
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
        sources.push(source);
        views.push(SessionDraftItemView {
            key: SessionDraftKey {
                run_id: api_run_id(harness::RunId::new(item.run_id)),
                turn_id: item.turn_id.map(harness::TurnId::new).map(api_turn_id),
                generation: item.generation,
                item_id: item.item_id,
            },
            kind,
            text: item.text,
            start_offset: item.start_offset,
            end_offset: item.end_offset,
        });
    }
    Ok(Captured {
        view: SessionFollowSnapshot {
            head: EventCursor {
                seq: head.map_or(0, |p| p.seq.as_u64()),
            },
            revision,
            items: views,
        },
        sources,
    })
}

impl Captured {
    /// The store retains a short tail in its snapshot. Send bounded pieces of any preceding
    /// text until this connection has the full captured prefix. Other readers progress independently.
    pub(super) async fn visible_page(
        &self,
        store: &PgStore,
        session: &SessionId,
        prior: Option<&SessionFollowSnapshot>,
    ) -> Result<Option<(SessionFollowSnapshot, bool)>, AgentApiError> {
        let mut page = self.view.clone();
        let mut complete = true;
        for (item, source) in page.items.iter_mut().zip(&self.sources) {
            let old = prior.and_then(|p| p.items.iter().find(|old| old.key == item.key));
            let from = match old {
                Some(old)
                    if old.kind == item.kind
                        && old.end_offset <= item.end_offset
                        && (old.end_offset < item.start_offset
                            || matching_suffix(old, item).is_some()) =>
                {
                    old.end_offset
                }
                _ => 0,
            };
            if from >= item.start_offset {
                continue;
            }
            let limit = (item.end_offset - from).min(SESSION_DRAFT_SNAPSHOT_BYTES as u64) as usize;
            let Some(bytes) = store
                .read_visible_draft_range(session, source, &item.key.item_id, from, limit)
                .await
                .map_err(map_session_store_error)?
            else {
                // Retirement or retry won the race with a read of a captured draft.
                return Ok(None);
            };
            let text = utf8_prefix(bytes)?;
            let end = from + text.len() as u64;
            complete &= end == item.end_offset;
            item.start_offset = from;
            item.end_offset = end;
            item.text = text;
        }
        Ok(Some((page, complete)))
    }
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

pub(super) fn preserves_order(prior: &SessionFollowSnapshot, next: &SessionFollowSnapshot) -> bool {
    // A put appends a new item. A replacement snapshot also represents reordering surviving
    // items or inserting a new one ahead of an existing item.
    let existing = prior
        .items
        .iter()
        .filter(|old| next.items.iter().any(|new| new.key == old.key));
    let added = next
        .items
        .iter()
        .filter(|new| prior.items.iter().all(|old| old.key != new.key));
    existing
        .chain(added)
        .map(|item| &item.key)
        .eq(next.items.iter().map(|item| &item.key))
}

pub(super) fn draft_update(
    prior: &SessionFollowSnapshot,
    next: &SessionFollowSnapshot,
) -> Option<Frame> {
    if prior == next {
        return None;
    }
    if !preserves_order(prior, next) {
        return Some(Frame::Snapshot(next.clone()));
    }
    let mut changes: Vec<_> = prior
        .items
        .iter()
        .filter(|old| next.items.iter().all(|new| old.key != new.key))
        .map(|old| SessionDraftChange::Remove {
            key: old.key.clone(),
        })
        .collect();
    for item in &next.items {
        let old = prior.items.iter().find(|p| p.key == item.key);
        if old == Some(item) || old.is_some_and(|old| matching_suffix(old, item) == Some("")) {
            continue;
        }
        let change = old
            .and_then(|old| append_delta(old, item))
            .unwrap_or_else(|| SessionDraftChange::Put { item: item.clone() });
        changes.push(change);
    }
    if changes.is_empty() && prior.head == next.head && prior.revision == next.revision {
        return None;
    }
    Some(Frame::Delta {
        head: next.head,
        from_revision: prior.revision,
        revision: next.revision,
        changes,
    })
}

fn append_delta(
    old: &SessionDraftItemView,
    new: &SessionDraftItemView,
) -> Option<SessionDraftChange> {
    let suffix = matching_suffix(old, new)?;
    Some(SessionDraftChange::Append {
        key: new.key.clone(),
        from_offset: old.end_offset,
        text: suffix.to_owned(),
        start_offset: 0,
        end_offset: new.end_offset,
    })
}

/// Compare the shared byte interval even when the store and this connection retain windows
/// starting at different offsets. Clients have already received every byte before old.end_offset.
fn matching_suffix<'a>(
    old: &SessionDraftItemView,
    new: &'a SessionDraftItemView,
) -> Option<&'a str> {
    if old.kind != new.kind || old.end_offset > new.end_offset {
        return None;
    }
    let start = old.start_offset.max(new.start_offset);
    let begin_old = usize::try_from(start.checked_sub(old.start_offset)?).ok()?;
    let begin_new = usize::try_from(start.checked_sub(new.start_offset)?).ok()?;
    let end_new = usize::try_from(old.end_offset.checked_sub(new.start_offset)?).ok()?;
    if old.text.get(begin_old..)? != new.text.get(begin_new..end_new)? {
        return None;
    }
    new.text.get(end_new..)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn item(id: &str, start: u64, text: &str) -> SessionDraftItemView {
        SessionDraftItemView {
            key: SessionDraftKey {
                run_id: "run_1".into(),
                turn_id: Some("turn_3".into()),
                generation: "2".into(),
                item_id: id.into(),
            },
            kind: SessionDraftKind::Assistant,
            start_offset: start,
            end_offset: start + text.len() as u64,
            text: text.into(),
        }
    }

    fn at(seq: u64, revision: u64, items: Vec<SessionDraftItemView>) -> SessionFollowSnapshot {
        SessionFollowSnapshot {
            head: EventCursor { seq },
            revision,
            items,
        }
    }

    #[test]
    fn rolling_utf8_tails_send_only_the_new_suffix_and_retire_missing_items() {
        let old = item("message", 0, "αβγ");
        let now = item("message", 2, "βγ猫");
        let other = item("tool", 0, "busy");
        let prior = at(8, 9, vec![other.clone(), old]);
        let next = at(10, 12, vec![now.clone()]);
        assert_eq!(
            draft_update(&prior, &next),
            Some(Frame::Delta {
                head: next.head,
                from_revision: 9,
                revision: 12,
                changes: vec![
                    SessionDraftChange::Remove { key: other.key },
                    SessionDraftChange::Append {
                        key: now.key,
                        from_offset: 6,
                        start_offset: 0,
                        end_offset: 9,
                        text: "猫".into()
                    },
                ],
            })
        );
    }

    #[test]
    fn reset_superseded_attempt_or_reordered_items_without_splicing_the_old_text() {
        let old = item("answer", 0, "old");
        let mut replacement = item("answer", 0, "new");
        replacement.key.generation = "3".into();
        let prior = at(6, 4, vec![old.clone()]);
        let only_new = at(6, 6, vec![replacement.clone()]);
        assert_eq!(
            draft_update(&prior, &only_new),
            Some(Frame::Delta {
                head: prior.head,
                from_revision: 4,
                revision: 6,
                changes: vec![
                    SessionDraftChange::Remove {
                        key: old.key.clone()
                    },
                    SessionDraftChange::Put {
                        item: replacement.clone()
                    }
                ],
            })
        );
        let reordered = at(7, 7, vec![replacement, old]);
        assert_eq!(
            draft_update(&prior, &reordered),
            Some(Frame::Snapshot(reordered))
        );
        assert_eq!(draft_update(&prior, &prior), None);
        let new_head = at(7, 4, prior.items.clone());
        assert_eq!(
            draft_update(&prior, &new_head),
            Some(Frame::Delta {
                head: new_head.head,
                from_revision: 4,
                revision: 4,
                changes: vec![],
            })
        );
    }

    #[test]
    fn maximum_escaped_snapshot_and_delta_fit_in_a_follow_frame() {
        use harness::storage::{SESSION_DRAFT_MAX_ITEM_ID_BYTES, SESSION_DRAFT_MAX_ITEMS};
        let text = "\u{1}".repeat(SESSION_DRAFT_SNAPSHOT_BYTES);
        let items: Vec<_> = (0..SESSION_DRAFT_MAX_ITEMS)
            .map(|index| {
                let mut item = item(
                    &format!(
                        "{index:04}{}",
                        "\u{1}".repeat(SESSION_DRAFT_MAX_ITEM_ID_BYTES - 4)
                    ),
                    0,
                    &text,
                );
                item.key.generation =
                    "x".repeat(environment_protocol::ids::GENERAL_ID_MAX_BYTES as usize);
                item.key.run_id = api_run_id(harness::RunId::new(u64::MAX));
                item.key.turn_id = Some(api_turn_id(harness::TurnId::new(u64::MAX)));
                item
            })
            .collect();
        let current = at(u64::MAX, u64::MAX, items.clone());
        let mut changes: Vec<_> = items
            .iter()
            .map(|item| SessionDraftChange::Remove {
                key: item.key.clone(),
            })
            .collect();
        changes.extend(items.into_iter().map(|item| SessionDraftChange::Append {
            key: item.key,
            text: item.text,
            start_offset: 0,
            from_offset: u64::MAX - SESSION_DRAFT_SNAPSHOT_BYTES as u64,
            end_offset: u64::MAX,
        }));
        let delta = Frame::Delta {
            head: current.head,
            from_revision: u64::MAX - 1,
            revision: u64::MAX,
            changes,
        };
        for frame in [Frame::Snapshot(current), delta] {
            let mut count = super::super::ByteCount(0);
            serde_json::to_writer(&mut count, &frame).unwrap();
            assert!(
                count.0 <= super::super::MAX_EVENTS_BYTES,
                "frame exceeds byte budget"
            );
        }
    }

    #[test]
    fn chunk_boundary_waits_for_complete_utf8() {
        let bytes = "ab猫".as_bytes();
        assert_eq!(utf8_prefix(bytes[..4].to_vec()).unwrap(), "ab");
        assert_eq!(utf8_prefix(bytes[2..].to_vec()).unwrap(), "猫");
    }
}
