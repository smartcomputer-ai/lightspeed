//! Public read-side projection for external sessions. Only detail and transcript
//! reads fetch native message batches; listing runs only uses control events.
use super::*;
use harness::external::{ExternalCodec, ExternalEvent, ExternalInteractionOption, acp};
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

async fn assistant_chunks(
    blobs: &dyn BlobStore,
    driver: &str,
    batch: &BlobRef,
    replay: bool,
) -> Result<Vec<String>, AgentApiError> {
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
    let mut chunks = Vec::new();
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        // A malformed frame interrupts the run. Its bytes remain in the batch;
        // the failure must not hide valid text that the harness sent before it.
        if let Ok(Some(chunk)) = acp::project_text(line)
            && chunk.role == acp::AcpTextRole::Assistant
        {
            chunks.push(chunk.text);
        }
    }
    Ok(chunks)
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
        ExternalEvent::Closed {} => SessionEventKindView::SessionClosed,
        ExternalEvent::RunAccepted {
            run_id,
            submission_id,
            source,
            requested_by,
            ..
        } => {
            joins.submission_id = submission_id.map(|v| v.as_str().to_owned());
            let mut entries = project_context_entry_inputs(source.input());
            for (view, entry) in entries.iter_mut().zip(source.input()) {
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

            SessionEventKindView::RunAccepted {
                run_id: id(run_id),
                submission_id: joins.submission_id.clone(),
                source: RunAcceptedSourceView::Input { entries },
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
        } => SessionEventKindView::ExternalCapabilitiesNegotiated {
            instance_id,
            load_session,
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
            ..
        } => SessionEventKindView::ExternalCommandDispatched {
            instance_id,
            operation_id,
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
        } => SessionEventKindView::ExternalUpdatesImported {
            text: assistant_chunks(blobs, &driver, &batch_ref, replay).await?,
            driver,
            instance_id,
            from,
            through,
            batch_ref: batch_ref.as_str().into(),
        },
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
        let mut earlier_events_omitted = first > self.start.as_u64();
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
                if entry.event.kind == harness::external::kind::UPDATES_IMPORTED
                    && let ExternalEvent::UpdatesImported {
                        run_id: Some(number),
                        driver,
                        batch_ref,
                        replay,
                        ..
                    } = decode(&entry)?
                    && number == self.run_id
                {
                    for mut chunk in assistant_chunks(blobs, &driver, &batch_ref, replay)
                        .await?
                        .into_iter()
                        .rev()
                    {
                        if chunk.len() > remaining {
                            let offset = chunk.ceil_char_boundary(chunk.len() - remaining);
                            chunks.push(chunk.split_off(offset));
                            earlier_events_omitted = true;
                            break 'pages;
                        }
                        remaining -= chunk.len();
                        chunks.push(chunk);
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
        assert_eq!(
            assistant_chunks(&store, "acp-v1", &reference, false)
                .await
                .unwrap(),
            ["Hello", " world"]
        );
        assert!(
            assistant_chunks(&store, "acp-v1", &reference, true)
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
}
