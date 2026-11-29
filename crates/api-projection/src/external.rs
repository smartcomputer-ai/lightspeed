//! Public read-side projection for external sessions, including legacy raw batches.
use super::*;
use harness::external::{
    ExternalCodec, ExternalEvent, ExternalInteractionOption, ExternalItemKind, acp,
};
use harness::{
    BlobRef,
    storage::{ReadSessionEventRange, SessionStore},
};

fn decode(entry: &StoredSessionEntry) -> Result<ExternalEvent, AgentApiError> {
    ExternalCodec
        .decode_event(&entry.event)
        .map_err(|err| AgentApiError::internal(err.to_string()))
}

fn id(number: u64) -> String {
    api_run_id(RunId::new(number))
}

fn subject(title: &str, options: &[ExternalInteractionOption]) -> ApprovalSubjectView {
    ApprovalSubjectView::ExternalAgent {
        title: title.into(),
        options: options.iter().map(|o| o.name.clone()).collect(),
    }
}

async fn assistant_parts(
    blobs: &dyn BlobStore,
    driver: &str,
    batch: &BlobRef,
    replay: bool,
) -> Result<Vec<acp::AcpTranscriptPart>, AgentApiError> {
    if replay {
        return Ok(Vec::new());
    }
    if driver != "acp-v1" {
        return Err(AgentApiError::internal(format!(
            "unknown transcript driver {driver}"
        )));
    }
    let bytes = blobs
        .read_bytes(batch)
        .await
        .map_err(map_blob_store_error)?;
    let mut parts = Vec::new();
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        // A malformed frame interrupts the run. Its bytes remain in the batch;
        // the failure must not hide valid text that the harness sent before it.
        if let Ok(Some(part)) = acp::project_transcript_part(line) {
            parts.push(part);
        }
    }
    Ok(parts)
}

fn batch_text(
    parts: Vec<acp::AcpTranscriptPart>,
) -> (Vec<String>, Vec<api::ExternalAssistantPartView>) {
    let mut text = Vec::new();
    let mut layout = Vec::new();
    for part in parts {
        match part {
            acp::AcpTranscriptPart::Text(chunk) => {
                layout.push(api::ExternalAssistantPartView::Text {
                    text_index: text.len(),
                    message_id: chunk.message_id,
                });
                text.push(chunk.text);
            }
            acp::AcpTranscriptPart::Boundary => {
                layout.push(api::ExternalAssistantPartView::Boundary)
            }
        }
    }
    (text, layout)
}

async fn text_prefix(
    blobs: &dyn BlobStore,
    reference: &BlobRef,
    limit: usize,
) -> Result<(String, bool), AgentApiError> {
    let mut data = Vec::new();
    while data.len() <= limit {
        let length = (limit + 1 - data.len()).min(harness::storage::MAX_BLOB_RANGE_BYTES);
        let bytes = blobs
            .read_blob_range(reference, data.len() as u64, length)
            .await
            .map_err(map_blob_store_error)?;
        let count = bytes.len();
        data.extend(bytes);
        if count < length {
            break;
        }
    }
    let truncated = data.len() > limit;
    data.truncate(limit);
    let text = match std::str::from_utf8(&data) {
        Ok(text) => text,
        Err(error) if truncated && error.error_len().is_none() => {
            std::str::from_utf8(&data[..error.valid_up_to()]).expect("UTF-8 prefix")
        }
        Err(error) => return Err(AgentApiError::internal(error.to_string())),
    };
    Ok((text.to_owned(), truncated))
}

fn acp_tool_display(update: &Value) -> Option<ToolCallDisplayView> {
    use ToolCallDisplayGroup::{Edit, Execute, Explore, Mcp, Other};

    let input = &update["rawInput"];
    let title = update["title"].as_str().filter(|s| !s.is_empty());
    let path = || {
        first_string(input, &["file_path", "path"])
            .or_else(|| first_string(&update["locations"][0], &["path"]))
    };
    let (group, verb, target) = match update["kind"].as_str()? {
        "read" => (Explore, "Read", path()),
        "search" => (
            Explore,
            "Search",
            first_string(input, &["query", "pattern"]),
        ),
        "fetch" => (Explore, "Fetch", first_string(input, &["url"])),
        "edit" => (Edit, "Edit", path()),
        "delete" => (Edit, "Delete", path()),
        "move" => (Edit, "Move", path()),
        "execute" if input["server"].is_string() && input["tool"].is_string() => (
            Mcp,
            input["server"].as_str()?,
            first_string(input, &["tool"]),
        ),
        "execute" => {
            let command = command_display(input);
            // A shell adapter may supply a more readable title with the shell
            // invocation stripped from the start of the raw command.
            let target = match (&command, title) {
                (Some(command), Some(title)) if command.ends_with(title) => Some(title.to_owned()),
                (None, Some(title)) => Some(title.to_owned()),
                _ => command,
            };
            (Execute, "Run", target)
        }
        _ => (Other, "Tool call", None),
    };
    // Some adapters supply only a descriptive title such as "List files in src".
    let verb = if target.is_none() {
        title.unwrap_or(verb)
    } else {
        verb
    };
    Some(ToolCallDisplayView {
        group,
        verb: verb.chars().take(512).collect(),
        target: target.map(|s| s.chars().take(MAX_INLINE_TEXT_BYTES).collect()),
        detail: None,
    })
}

async fn external_tool_display(
    blobs: &dyn BlobStore,
    item: &harness::external::ExternalTranscriptItem,
) -> Result<Option<ToolCallDisplayView>, AgentApiError> {
    let Some(reference) = item.native_ref.as_ref().filter(|_| {
        matches!(
            item.kind,
            ExternalItemKind::ToolCall | ExternalItemKind::ToolResult
        )
    }) else {
        return Ok(None);
    };
    // The terminal snapshot can contain the entire command output. Keep the
    // read bounded; clients retain the original call's display on large results.
    let bytes = blobs
        .read_blob_range(reference, 0, 64 * 1024)
        .await
        .map_err(map_blob_store_error)?;
    Ok(serde_json::from_slice(&bytes)
        .ok()
        .and_then(|value| acp_tool_display(&value)))
}

async fn input_views(
    blobs: &dyn BlobStore,
    input: &[ContextEntryInput],
) -> Result<Vec<ContextEntryInputView>, AgentApiError> {
    let mut entries = project_context_entry_inputs(input);
    for (view, entry) in entries.iter_mut().zip(input) {
        if view.preview.is_none() {
            let mut bytes = blobs
                .read_blob_range(&entry.content.content_ref, 0, MAX_INLINE_TEXT_BYTES + 1)
                .await
                .map_err(map_blob_store_error)?;
            let truncated = bytes.len() > MAX_INLINE_TEXT_BYTES;
            bytes.truncate(MAX_INLINE_TEXT_BYTES);
            // Input was validated as UTF-8 on admission; the range may
            // end inside the last character.
            let prefix = std::str::from_utf8(&bytes).unwrap_or_else(|e| {
                std::str::from_utf8(&bytes[..e.valid_up_to()]).expect("valid UTF-8 prefix")
            });
            view.preview = Some(if truncated {
                format!("{prefix}…")
            } else {
                prefix.to_owned()
            });
        }
    }
    Ok(entries)
}

pub(super) async fn project_entry(
    blobs: &dyn BlobStore,
    session_id: &SessionId,
    entry: &StoredSessionEntry,
) -> Result<SessionEventView, AgentApiError> {
    let event = decode(entry)?;
    let mut joins = EventJoinsView {
        run_id: event.run_id().map(id),
        ..Default::default()
    };
    let kind = match event {
        ExternalEvent::AgentMessageAccepted { key, entry: note } => {
            let note = note.commit(
                ContextEntryId::new(entry.position.seq.as_u64()),
                Some(key),
                ContextEntrySource::ContextEdit,
                None,
            );
            SessionEventKindView::ExternalAgentMessageAccepted {
                entry: Box::new(
                    CoreAgentProjector::new(blobs)
                        .project_context_entry(&note, None)
                        .await?,
                ),
            }
        }
        ExternalEvent::TranscriptItemCommitted { item, .. } => {
            let (text, text_truncated) = match &item.text_ref {
                Some(reference)
                    if matches!(
                        item.kind,
                        ExternalItemKind::Assistant | ExternalItemKind::Reasoning
                    ) =>
                {
                    (
                        Some(
                            blobs
                                .read_text(reference)
                                .await
                                .map_err(map_blob_store_error)?,
                        ),
                        false,
                    )
                }
                Some(reference) => {
                    let (value, truncated) =
                        text_prefix(blobs, reference, MAX_INLINE_TEXT_BYTES).await?;
                    (Some(value), truncated)
                }
                None => (None, false),
            };
            SessionEventKindView::ExternalTranscriptItemCommitted {
                item: api::ExternalTranscriptItemView {
                    display: external_tool_display(blobs, &item).await?,
                    duration_ms: item.duration_ms,
                    item_id: item.item_id,
                    native_id: item.native_id,
                    title: item.title,
                    status: item.status,
                    kind: match item.kind {
                        ExternalItemKind::Assistant => {
                            api::ExternalTranscriptItemKindView::Assistant
                        }
                        ExternalItemKind::Reasoning => {
                            api::ExternalTranscriptItemKindView::Reasoning
                        }
                        ExternalItemKind::ToolCall => api::ExternalTranscriptItemKindView::ToolCall,
                        ExternalItemKind::ToolResult => {
                            api::ExternalTranscriptItemKindView::ToolResult
                        }
                    },
                    native_ref: item.native_ref.map(|reference| reference.to_string()),
                    text_ref: item.text_ref.map(|reference| reference.to_string()),
                    text,
                    text_truncated,
                },
            }
        }
        ExternalEvent::Opened {
            environment_id,
            agent_id,
            driver,
            cwd,
        } => SessionEventKindView::ExternalSessionOpened {
            environment_id,
            agent_id,
            driver,
            cwd,
        },
        ExternalEvent::ConfigChanged { revision, .. } => {
            SessionEventKindView::SessionConfigChanged {
                model: None,
                revision,
            }
        }
        ExternalEvent::Closed {} => SessionEventKindView::SessionClosed,
        ExternalEvent::RunAccepted {
            run_id,
            submission_id,
            source,
            requested_by,
            ..
        } => {
            joins.submission_id = submission_id.map(|v| v.as_str().to_owned());
            let entries = input_views(blobs, source.input()).await?;
            SessionEventKindView::RunAccepted {
                run_id: id(run_id),
                submission_id: joins.submission_id.clone(),
                source: RunAcceptedSourceView::Input { entries },
                requested_by: attribution(requested_by.as_ref()),
            }
        }
        ExternalEvent::SteeringAccepted {
            run_id,
            submission_id,
            input,
            requested_by,
        } => {
            joins.submission_id = Some(submission_id.as_str().to_owned());
            SessionEventKindView::RunSteeringAccepted {
                run_id: id(run_id),
                steering_id: api_steering_id(harness::SteeringId::new(entry.position.seq.as_u64())),
                input: input_views(blobs, &input).await?,
                requested_by: attribution(requested_by.as_ref()),
            }
        }
        ExternalEvent::RunStarted { run_id } => {
            SessionEventKindView::RunStarted { run_id: id(run_id) }
        }
        ExternalEvent::CancellationRequested {
            run_id,
            requested_by,
        } => SessionEventKindView::RunCancellationRequested {
            run_id: id(run_id),
            requested_by: attribution(requested_by.as_ref()),
        },
        ExternalEvent::RunCompleted {
            run_id, output_ref, ..
        } => SessionEventKindView::RunCompleted {
            run_id: id(run_id),
            output: output_ref.map(|blob| content_ref_to_api(&harness::ContentRef::text(blob))),
        },
        ExternalEvent::RunFailed { run_id, reason } => SessionEventKindView::RunFailed {
            run_id: id(run_id),
            kind: RunFailureKindView::Internal,
            message: reason,
        },
        ExternalEvent::RunInterrupted { run_id, reason } => SessionEventKindView::RunFailed {
            run_id: id(run_id),
            kind: RunFailureKindView::AgentInterrupted,
            message: reason,
        },
        ExternalEvent::RunCancelled { run_id } => SessionEventKindView::RunCancelled {
            run_id: id(run_id),
            requested_by: None,
        },
        ExternalEvent::InteractionRequested {
            run_id,
            interaction_id,
            subject: title,
            options,
        } => SessionEventKindView::ApprovalRequested {
            run_id: id(run_id),
            approval_id: interaction_id,
            subject: subject(&title, &options),
        },
        ExternalEvent::InteractionExpired {
            run_id,
            interaction_id,
        } => SessionEventKindView::ApprovalCancelled {
            run_id: id(run_id),
            approval_id: interaction_id,
        },
        ExternalEvent::InteractionDecided {
            run_id,
            interaction_id,
            decision,
            note,
            decided_by,
            ..
        } => SessionEventKindView::ApprovalDecided {
            run_id: id(run_id),
            approval_id: interaction_id,
            decision: match decision {
                harness::ApprovalDecision::Approved => ApprovalDecisionKind::Approve,
                harness::ApprovalDecision::Rejected => ApprovalDecisionKind::Reject,
            },
            note,
            decided_by: attribution(decided_by.as_ref()),
        },
        ExternalEvent::InstanceStarted { instance_id } => {
            SessionEventKindView::ExternalInstanceStarted { instance_id }
        }
        ExternalEvent::InstanceStopped { instance_id } => {
            SessionEventKindView::ExternalInstanceStopped { instance_id }
        }
        ExternalEvent::InstanceLost {
            instance_id,
            reason,
        } => SessionEventKindView::ExternalInstanceLost {
            instance_id,
            reason,
        },
        ExternalEvent::CapabilitiesNegotiated {
            instance_id,
            load_session,
            supports_steering,
        } => SessionEventKindView::ExternalCapabilitiesNegotiated {
            instance_id,
            load_session,
            supports_steering,
        },
        ExternalEvent::ConversationBound {
            instance_id,
            conversation_id,
            restored,
        } => SessionEventKindView::ExternalConversationBound {
            instance_id,
            conversation_id,
            restored,
        },
        ExternalEvent::CommandDispatched {
            instance_id,
            operation_id,
            agent_messages,
            ..
        } => SessionEventKindView::ExternalCommandDispatched {
            instance_id,
            operation_id,
            agent_message_warning: agent_messages.as_ref().and_then(|notes| notes.warning()),
        },
        ExternalEvent::Gap {
            instance_id,
            from,
            through,
            ..
        } => SessionEventKindView::ExternalJournalGap {
            instance_id,
            from,
            through,
        },
        ExternalEvent::UpdatesImported {
            instance_id,
            from,
            through,
            batch_ref,
            driver,
            replay,
            ..
        } => {
            let (text, parts) =
                batch_text(assistant_parts(blobs, &driver, &batch_ref, replay).await?);
            SessionEventKindView::ExternalUpdatesImported {
                text,
                parts,
                replay,
                driver,
                instance_id,
                from,
                through,
                batch_ref: batch_ref.as_str().into(),
            }
        }
    };
    Ok(SessionEventView {
        cursor: event_cursor(entry.position.seq),
        session_id: session_id.as_str().into(),
        observed_at_ms: entry.observed_at_ms,
        joins,
        kind,
    })
}

pub struct ExternalRun {
    pub run_id: u64,
    source: RunSource,
    start: EventSeq,
    end: Option<EventSeq>,
    accepted_ms: u64,
    started_ms: Option<u64>,
    finished_ms: Option<u64>,
    pub status: ApiRunStatus,
    pending: BTreeMap<String, PendingApprovalView>,
    failure: Option<api::RunFailureView>,
    output: Option<BlobRef>,
}

pub fn external_runs(
    entries: &[StoredSessionEntry],
) -> Result<BTreeMap<u64, ExternalRun>, AgentApiError> {
    let mut runs = BTreeMap::new();
    for entry in entries {
        let event = decode(entry)?;
        let Some(run_id) = event.run_id() else {
            continue;
        };
        let at = entry.observed_at_ms;
        if let ExternalEvent::RunAccepted { source, .. } = event {
            runs.insert(
                run_id,
                ExternalRun {
                    run_id,
                    source,
                    start: entry.position.seq,
                    end: None,
                    accepted_ms: at,
                    started_ms: None,
                    finished_ms: None,
                    status: ApiRunStatus::Queued,
                    pending: BTreeMap::new(),
                    failure: None,
                    output: None,
                },
            );
            continue;
        }
        let run = runs
            .get_mut(&run_id)
            .ok_or_else(|| AgentApiError::internal("external run has no admission"))?;
        match event {
            ExternalEvent::RunStarted { .. } => {
                run.status = ApiRunStatus::Running;
                run.started_ms = Some(at);
            }
            ExternalEvent::CancellationRequested { .. } => run.status = ApiRunStatus::Cancelling,
            ExternalEvent::RunCompleted { output_ref, .. } => {
                run.output = output_ref;
                run.status = ApiRunStatus::Completed;
            }
            ExternalEvent::RunCancelled { .. } => run.status = ApiRunStatus::Cancelled,
            ExternalEvent::RunFailed { ref reason, .. }
            | ExternalEvent::RunInterrupted { ref reason, .. } => {
                run.status = ApiRunStatus::Failed;
                run.failure = Some(api::RunFailureView {
                    kind: if matches!(event, ExternalEvent::RunInterrupted { .. }) {
                        RunFailureKindView::AgentInterrupted
                    } else {
                        RunFailureKindView::Internal
                    },
                    message: reason.clone(),
                    message_truncated: false,
                });
            }
            ExternalEvent::InteractionRequested {
                interaction_id,
                subject: title,
                options,
                ..
            } => {
                run.pending.insert(
                    interaction_id.clone(),
                    PendingApprovalView {
                        approval_id: interaction_id,
                        requested_at_ms: at,
                        subject: subject(&title, &options),
                    },
                );
                run.status = ApiRunStatus::Parked;
            }
            ExternalEvent::InteractionDecided { interaction_id, .. }
            | ExternalEvent::InteractionExpired { interaction_id, .. } => {
                run.pending.remove(&interaction_id);
                if run.pending.is_empty() && run.status == ApiRunStatus::Parked {
                    run.status = ApiRunStatus::Running;
                }
            }
            _ => continue,
        }
        if matches!(
            run.status,
            ApiRunStatus::Completed | ApiRunStatus::Failed | ApiRunStatus::Cancelled
        ) && run.end.is_none()
        {
            run.end = Some(entry.position.seq);
            run.finished_ms = Some(at);
            run.pending.clear();
        }
    }
    Ok(runs)
}

impl ExternalRun {
    pub async fn summary(&self, blobs: &dyn BlobStore) -> Result<RunSummaryView, AgentApiError> {
        Ok(RunSummaryView {
            id: id(self.run_id),
            status: self.status,
            accepted_at_ms: self.accepted_ms,
            started_at_ms: self.started_ms,
            finished_at_ms: self.finished_ms,
            source: CoreAgentProjector::new(blobs)
                .project_run_summary_source(Some(&self.source))
                .await?,
            usage: None,
            pending_approvals: self.pending.values().cloned().collect(),
            failure: self.failure.clone(),
        })
    }

    pub async fn detail(
        &self,
        sessions: &dyn SessionStore,
        blobs: &dyn BlobStore,
        record: &SessionRecord,
    ) -> Result<RunView, AgentApiError> {
        // Read newest-first so a detail request for a multi-day run has a
        // bounded cost. The complete stream is available by event cursor.
        const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
        const MAX_EVENTS: u64 = 20_000;
        let end = self
            .end
            .or(record.head.as_ref().map(|h| h.seq))
            .unwrap_or(self.start)
            .as_u64();
        let first = self.start.as_u64().max(end.saturating_sub(MAX_EVENTS));
        let mut through = end;
        let mut remaining = MAX_TEXT_BYTES;
        let mut chunks = Vec::new();
        let mut message_id = None;
        let mut latest_instance = None;
        let mut earlier_events_omitted = first > self.start.as_u64();
        // A modern completed run records the final native assistant item directly.
        if let Some(reference) = &self.output {
            chunks.push(
                blobs
                    .read_text(reference)
                    .await
                    .map_err(map_blob_store_error)?,
            );
            earlier_events_omitted = false;
            through = first;
        }
        'pages: while through > first {
            let after = first.max(through.saturating_sub(128));
            let page = sessions
                .read_range(ReadSessionEventRange {
                    session_id: record.session_id.clone(),
                    after: EventSeq::new(after),
                    through: EventSeq::new(through),
                    limit: 128,
                })
                .await
                .map_err(map_session_store_error)?;
            if page.entries.len() as u64 != through - after {
                return Err(AgentApiError::internal("missing external run history"));
            }
            through = after;
            for entry in page.entries.into_iter().rev() {
                if entry.event.kind == harness::external::kind::TRANSCRIPT_ITEM_COMMITTED
                    && let ExternalEvent::TranscriptItemCommitted { run_id, item, .. } =
                        decode(&entry)?
                    && run_id == self.run_id
                {
                    if item.kind == ExternalItemKind::Assistant
                        && let Some(reference) = item.text_ref
                    {
                        chunks.push(
                            blobs
                                .read_text(&reference)
                                .await
                                .map_err(map_blob_store_error)?,
                        );
                    }
                    break 'pages;
                }
                if entry.event.kind == harness::external::kind::GAP
                    && decode(&entry)?.run_id() == Some(self.run_id)
                {
                    break 'pages;
                }
                if entry.event.kind == harness::external::kind::UPDATES_IMPORTED
                    && let ExternalEvent::UpdatesImported {
                        run_id: Some(number),
                        instance_id,
                        driver,
                        batch_ref,
                        replay,
                        ..
                    } = decode(&entry)?
                    && number == self.run_id
                    && !replay
                {
                    if latest_instance
                        .as_ref()
                        .is_some_and(|id| id != &instance_id)
                    {
                        break 'pages;
                    }
                    latest_instance = Some(instance_id);
                    let parts = assistant_parts(blobs, &driver, &batch_ref, replay).await?;
                    for part in parts.into_iter().rev() {
                        let acp::AcpTranscriptPart::Text(chunk) = part else {
                            break 'pages;
                        };
                        if !chunks.is_empty() && chunk.message_id != message_id {
                            break 'pages;
                        }
                        message_id = chunk.message_id;
                        let mut text = chunk.text;
                        if text.len() > remaining {
                            let offset = text.ceil_char_boundary(text.len() - remaining);
                            chunks.push(text.split_off(offset));
                            earlier_events_omitted = true;
                            break 'pages;
                        }
                        remaining -= text.len();
                        chunks.push(text);
                    }
                }
            }
        }
        chunks.reverse();
        let output = chunks.concat();
        Ok(RunView {
            id: id(self.run_id),
            status: self.status,
            output: self
                .output
                .clone()
                .map(|blob| content_ref_to_api(&harness::ContentRef::text(blob))),
            output_text: (!output.is_empty()).then_some(output),
            started_at_ms: self.started_ms,
            finished_at_ms: self.finished_ms,
            source: RunViewSource::Input {
                items: CoreAgentProjector::new(blobs)
                    .project_input_entries(self.source.input())
                    .await?,
            },
            entries: Vec::new(),
            tool_batches: Vec::new(),
            usage: None,
            pending_approvals: self.pending.values().cloned().collect(),
            failure: self.failure.clone(),
            earlier_events_omitted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::storage::{
        AppendSessionEvents, CreateSession, InMemoryBlobStore, InMemorySessionStore, SessionEngine,
    };

    fn text_frame(kind: &str, text: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s",
                "update": {
                    "sessionUpdate": kind,
                    "content": { "type": "text", "text": text }
                }
            }
        }))
        .unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn accepted_external_notes_keep_their_sender_and_log_identity() {
        let blobs = InMemoryBlobStore::new();
        let content_ref = blobs.put_bytes(b"a finding".to_vec()).await.unwrap();
        for seq in [8, 30] {
            let key = format!("runtime.agent_message.{seq}");
            let raw = ExternalEvent::AgentMessageAccepted {
                key: harness::ContextEntryKey::new(&key),
                entry: ContextEntryInput {
                    origin: Some("agent:sender".into()),
                    kind: ContextEntryKind::Message {
                        role: ContextMessageRole::User,
                    },
                    content: harness::ContentRef::text(content_ref.clone()),
                    preview: None,
                    provenance_ref: None,
                    token_estimate: None,
                },
            }
            .uncommitted(1)
            .unwrap();
            let stored = StoredSessionEntry {
                position: harness::SessionPosition {
                    seq: EventSeq::new(seq),
                },
                observed_at_ms: 1,
                joins: raw.joins,
                event: raw.event,
            };
            let view = project_entry(&blobs, &SessionId::new("recipient"), &stored)
                .await
                .unwrap();
            let SessionEventKindView::ExternalAgentMessageAccepted { entry: note } = view.kind
            else {
                panic!("expected an accepted external agent note")
            };
            assert_eq!(note.id, api_item_id(ContextEntryId::new(seq)));
            assert_eq!(note.key.as_deref(), Some(key.as_str()));
            assert_eq!(note.text.as_deref(), Some("a finding"));
            assert_eq!(note.origin.as_deref(), Some("agent:sender"));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dispatch_reports_skipped_and_deferred_notes_only_when_relevant() {
        use harness::external::ExternalAgentMessageDispatch;
        let blobs = InMemoryBlobStore::new();
        let normal = ExternalAgentMessageDispatch {
            through: 3,
            undeliverable: vec![],
            deferred: false,
            max_message_bytes: 4096,
        };
        let warning = ExternalAgentMessageDispatch {
            undeliverable: vec![2],
            deferred: true,
            ..normal.clone()
        };
        for (notes, omitted) in [(None, false), (Some(normal), false), (Some(warning), true)] {
            let raw = ExternalEvent::CommandDispatched {
                run_id: Some(1),
                instance_id: "instance".into(),
                operation_id: "prompt".into(),
                agent_messages: notes,
            }
            .uncommitted(0)
            .unwrap();
            let stored = StoredSessionEntry {
                position: harness::SessionPosition {
                    seq: EventSeq::new(9),
                },
                observed_at_ms: 0,
                joins: raw.joins,
                event: raw.event,
            };
            let view = project_entry(&blobs, &SessionId::new("session"), &stored)
                .await
                .unwrap();
            let SessionEventKindView::ExternalCommandDispatched {
                agent_message_warning,
                ..
            } = view.kind
            else {
                panic!("expected command dispatch")
            };
            if omitted {
                let warning = agent_message_warning.expect("visible delivery issue");
                assert!(warning.contains("events 2") && warning.contains("4096-byte"));
                assert!(warning.contains("remain queued"));
            } else {
                assert!(agent_message_warning.is_none());
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sealed_messages_reopen_in_full_and_tool_results_have_utf8_previews() {
        use harness::external::ExternalTranscriptItem;
        let blobs = InMemoryBlobStore::new();
        let long = "€".repeat(700_000);
        let reference = blobs.put_bytes(long.as_bytes().to_vec()).await.unwrap();
        for kind in [
            ExternalItemKind::Assistant,
            ExternalItemKind::Reasoning,
            ExternalItemKind::ToolResult,
        ] {
            let event = ExternalEvent::TranscriptItemCommitted {
                run_id: 1,
                instance_id: "instance".into(),
                item: ExternalTranscriptItem {
                    duration_ms: None,
                    kind,
                    item_id: "item".into(),
                    text_ref: Some(reference.clone()),
                    native_ref: None,
                    native_id: None,
                    title: None,
                    status: None,
                },
            }
            .uncommitted(1)
            .unwrap();
            let stored = StoredSessionEntry {
                position: harness::session::SessionPosition {
                    seq: EventSeq::new(1),
                },
                observed_at_ms: 1,
                joins: event.joins,
                event: event.event,
            };
            let view = project_entry(&blobs, &SessionId::new("s"), &stored)
                .await
                .unwrap();
            let SessionEventKindView::ExternalTranscriptItemCommitted { item } = view.kind else {
                panic!("expected committed transcript item")
            };
            if kind == ExternalItemKind::ToolResult {
                assert!(item.text_truncated);
                assert_eq!(
                    item.text.as_deref(),
                    Some(&long[..long.floor_char_boundary(MAX_INLINE_TEXT_BYTES)])
                );
            } else {
                assert!(!item.text_truncated);
                assert_eq!(item.text.as_deref(), Some(long.as_str()));
            }
        }
    }

    #[test]
    fn external_tool_display_uses_the_reported_activity_and_preserves_custom_titles() {
        use serde_json::json;
        let read = acp_tool_display(&json!({
            "kind":"read", "title":"Read file", "locations":[{"path":"/work/README.md"}]
        }))
        .unwrap();
        assert_eq!(read.group, ToolCallDisplayGroup::Explore);
        assert_eq!(read.verb, "Read");
        assert_eq!(read.target.as_deref(), Some("/work/README.md"));
        let run = acp_tool_display(&json!({
            "kind":"execute", "title":"cargo test", "rawInput":{"command":"cargo test","cwd":"/work"}
        })).unwrap();
        assert_eq!(run.group, ToolCallDisplayGroup::Execute);
        assert_eq!(run.verb, "Run");
        assert_eq!(run.target.as_deref(), Some("cargo test"));
        let custom = acp_tool_display(&json!({"kind":"other","title":"Consult teammate"})).unwrap();
        assert_eq!(custom.group, ToolCallDisplayGroup::Other);
        assert_eq!(custom.verb, "Consult teammate");
        assert!(custom.target.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn raw_batch_projects_only_new_assistant_text_and_survives_a_bad_last_frame() {
        let store = InMemoryBlobStore::default();
        let mut bytes = Vec::new();
        for (kind, text) in [
            ("agent_message_chunk", "Hello"),
            ("user_message_chunk", "question"),
            ("agent_message_chunk", " world"),
        ] {
            bytes.extend(text_frame(kind, text));
            bytes.push(b'\n');
        }
        bytes.extend(b"bad frame\n");
        let reference = store.put_bytes(bytes.clone()).await.unwrap();
        let (text, parts) = batch_text(
            assistant_parts(&store, "acp-v1", &reference, false)
                .await
                .unwrap(),
        );
        assert_eq!(text, ["Hello", " world"]);
        use api::ExternalAssistantPartView::{Boundary, Text};
        assert_eq!(
            parts,
            [
                Text {
                    text_index: 0,
                    message_id: None
                },
                Boundary,
                Text {
                    text_index: 1,
                    message_id: None
                },
            ]
        );
        assert!(
            assistant_parts(&store, "acp-v1", &reference, true)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.read_bytes(&reference).await.unwrap(), bytes);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn long_run_detail_keeps_a_utf8_suffix_and_events_retain_the_full_text() {
        let blobs = InMemoryBlobStore::new();
        let sessions = InMemorySessionStore::new();
        let session_id = SessionId::new("long-transcript");
        let record = sessions
            .create_session_with_engine(
                CreateSession {
                    session_id: session_id.clone(),
                    display_name: None,
                    metadata: Default::default(),
                    origin: None,
                    created_at_ms: 1,
                    delete_after_close_ms: None,
                },
                SessionEngine::External,
            )
            .await
            .unwrap();
        let mut events = vec![
            ExternalEvent::Opened {
                environment_id: "devbox".into(),
                agent_id: "agent".into(),
                driver: "acp".into(),
                cwd: Some("/work".into()),
            },
            ExternalEvent::RunAccepted {
                run_id: 1,
                submission_id: None,
                source: RunSource::Input { input: vec![] },
                requested_by: None,
                notify_on_terminal: vec![],
            },
            ExternalEvent::RunStarted { run_id: 1 },
        ];
        let chunk = "€".repeat(64 * 1024);
        let batch_ref = blobs
            .put_bytes(text_frame("agent_message_chunk", &chunk))
            .await
            .unwrap();
        for cursor in 1..=11 {
            events.push(ExternalEvent::UpdatesImported {
                run_id: Some(1),
                instance_id: "launch".into(),
                from: cursor,
                through: cursor,
                driver: "acp-v1".into(),
                batch_ref: batch_ref.clone(),
                replay: false,
            });
        }
        events.push(ExternalEvent::RunCompleted {
            run_id: 1,
            stop_reason: "end_turn".into(),
            output_ref: None,
        });
        let entries = sessions
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events: events
                    .iter()
                    .map(|event| event.uncommitted(1).unwrap())
                    .collect(),
            })
            .await
            .unwrap()
            .entries;
        let run = external_runs(&entries).unwrap().remove(&1).unwrap();
        let detail = run.detail(&sessions, &blobs, &record).await.unwrap();
        assert!(detail.earlier_events_omitted);
        let output = detail.output_text.unwrap();
        let full = chunk.repeat(11);
        let expected_suffix = full.ceil_char_boundary(full.len() - 2 * 1024 * 1024);
        assert_eq!(output, full[expected_suffix..]);

        let mut transcript = String::new();
        for entry in &entries {
            if let SessionEventKindView::ExternalUpdatesImported { text, .. } =
                project_entry(&blobs, &session_id, entry)
                    .await
                    .unwrap()
                    .kind
            {
                transcript.extend(text);
            }
        }
        assert_eq!(transcript, full);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn detail_tracks_only_the_latest_assistant_message_across_batches() {
        use serde_json::json;

        fn text(message_id: Option<&str>, value: &str) -> serde_json::Value {
            let mut update = json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": value }
            });
            if let Some(id) = message_id {
                update["messageId"] = id.into();
            }
            update
        }

        let tool = json!({ "sessionUpdate": "tool_call", "toolCallId": "t" });
        let usage = json!({ "sessionUpdate": "usage_update", "used": 1, "size": 10 });
        // Each row is a new imported batch (or gap) and its expected live reply.
        let steps = [
            ("one", false, Some(text(Some("a"), "intro")), Some("intro")),
            ("one", false, Some(tool.clone()), None),
            ("one", false, Some(text(Some("a"), "hi")), Some("hi")),
            ("one", false, Some(usage.clone()), Some("hi")),
            ("one", false, Some(text(Some("a"), "!")), Some("hi!")),
            ("one", false, Some(text(Some("b"), "new")), Some("new")),
            ("one", false, Some(text(None, "anon")), Some("anon")),
            ("two", true, Some(tool), Some("anon")),
            ("two", false, Some(usage), None),
            ("two", false, Some(text(None, "reply")), Some("reply")),
            ("two", false, None, None),
            (
                "two",
                false,
                Some(text(None, "after gap")),
                Some("after gap"),
            ),
        ];

        let sessions = InMemorySessionStore::new();
        let blobs = InMemoryBlobStore::new();
        let session_id = SessionId::new("assistant-messages");
        let mut record = sessions
            .create_session_with_engine(
                CreateSession {
                    session_id: session_id.clone(),
                    display_name: None,
                    metadata: Default::default(),
                    origin: None,
                    created_at_ms: 1,
                    delete_after_close_ms: None,
                },
                SessionEngine::External,
            )
            .await
            .unwrap();
        let accepted = ExternalEvent::RunAccepted {
            run_id: 1,
            submission_id: None,
            source: RunSource::Input { input: vec![] },
            requested_by: None,
            notify_on_terminal: vec![],
        };
        let mut events = vec![accepted.uncommitted(1).unwrap()];
        let mut expected_replies = Vec::new();
        for (index, (instance, replay, update, expected)) in steps.into_iter().enumerate() {
            let seq = index as u64 + 1;
            let event = if let Some(update) = update {
                let frame = json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "sessionId": "s", "update": update }
                });
                let batch_ref = blobs
                    .put_bytes(serde_json::to_vec(&frame).unwrap())
                    .await
                    .unwrap();
                ExternalEvent::UpdatesImported {
                    run_id: Some(1),
                    instance_id: instance.into(),
                    from: seq,
                    through: seq,
                    batch_ref,
                    replay,
                    driver: "acp-v1".into(),
                }
            } else {
                ExternalEvent::Gap {
                    run_id: Some(1),
                    instance_id: instance.into(),
                    from: seq,
                    through: seq,
                }
            };
            events.push(event.uncommitted(1).unwrap());
            expected_replies.push(expected);
        }
        let entries = sessions
            .append(AppendSessionEvents {
                session_id,
                expected_head: None,
                events,
            })
            .await
            .unwrap()
            .entries;
        let run = external_runs(&entries).unwrap().remove(&1).unwrap();
        for (entry, expected) in entries.iter().skip(1).zip(expected_replies) {
            record.head = Some(entry.position.clone());
            let detail = run.detail(&sessions, &blobs, &record).await.unwrap();
            assert_eq!(
                detail.output_text.as_deref(),
                expected,
                "at event {:?}",
                entry.position.seq
            );
        }
    }
}
