//! Public read-side projection for external sessions. Conversation content
//! projects as context entries in the shapes native sessions use, so clients
//! render both engines with one vocabulary. Supervision of the agent process
//! projects as one diagnostic kind.
use super::*;
use api::ExternalAgentDiagnosticView;
use harness::external::{
    ExternalCodec, ExternalEvent, ExternalInteractionOption, ExternalItemKind, ExternalRunFailure,
    ExternalTranscriptItem, kind,
};
use harness::{
    BlobRef,
    storage::{ReadSessionEventRange, SessionStore},
};
use std::collections::VecDeque;

/// Content events a run detail keeps besides the run's own input: the most
/// recent ones. The complete stream is available by event cursor.
const MAX_RUN_DETAIL_EVENTS: usize = 20_000;
/// A store page of a run's interval.
const RUN_EVENT_PAGE: usize = 512;

fn decode(entry: &StoredSessionEntry) -> Result<ExternalEvent, AgentApiError> {
    ExternalCodec
        .decode_event(&entry.event)
        .map_err(|err| AgentApiError::internal(err.to_string()))
}

fn id(number: u64) -> String {
    api_run_id(RunId::new(number))
}

/// An agent interaction as the API lists it: a permission is an approval
/// with its option names, and a form is a question with fields.
#[allow(clippy::too_many_arguments)]
fn interaction_view(
    run_id: u64,
    interaction_id: String,
    kind: harness::InteractionKind,
    blocking: bool,
    subject: String,
    options: &[ExternalInteractionOption],
    fields: &[harness::InteractionField],
    requested_at_ms: u64,
) -> InteractionView {
    InteractionView {
        interaction_id,
        run_id: id(run_id),
        kind: interaction_kind_to_api(kind),
        blocking,
        requested_at_ms,
        subject: match kind {
            harness::InteractionKind::Approval => InteractionSubjectView::ExternalAgent {
                title: subject,
                options: options.iter().map(|o| o.name.clone()).collect(),
            },
            harness::InteractionKind::Input => {
                InteractionSubjectView::Question { message: subject }
            }
        },
        fields: fields.iter().map(interaction_field_to_api).collect(),
    }
}

fn failure_kind(failure: ExternalRunFailure) -> RunFailureKindView {
    match failure {
        ExternalRunFailure::Agent => RunFailureKindView::Internal,
        ExternalRunFailure::ConversationLost => RunFailureKindView::ConversationLost,
    }
}

fn diagnostic(
    instance_id: String,
    diagnostic: ExternalAgentDiagnosticView,
) -> SessionEventKindView {
    SessionEventKindView::ExternalAgentDiagnostic {
        instance_id,
        diagnostic,
    }
}

/// The first `limit` bytes of a blob as text, with an ellipsis when the blob
/// is longer, and whether it is. Reads only the prefix.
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
    Ok(if truncated {
        (format!("{text}…"), true)
    } else {
        (text.to_owned(), false)
    })
}

fn tool_display(display: harness::external::ExternalToolDisplay) -> ToolCallDisplayView {
    use harness::external::ExternalToolGroup;
    ToolCallDisplayView {
        group: match display.group {
            ExternalToolGroup::Explore => ToolCallDisplayGroup::Explore,
            ExternalToolGroup::Edit => ToolCallDisplayGroup::Edit,
            ExternalToolGroup::Execute => ToolCallDisplayGroup::Execute,
            ExternalToolGroup::Mcp => ToolCallDisplayGroup::Mcp,
            ExternalToolGroup::Other => ToolCallDisplayGroup::Other,
        },
        verb: display.verb,
        target: display.target,
        detail: None,
    }
}

/// A tool call's status when the agent first reported it. Lightspeed sees no
/// separate start: a call the agent issued is in progress until its result
/// entry commits with the final status.
fn call_status(label: Option<&str>) -> ToolItemStatus {
    match label {
        Some("completed") => ToolItemStatus::Succeeded,
        Some("failed") => ToolItemStatus::Failed,
        _ => ToolItemStatus::Running,
    }
}

/// A tool result's final status. A call the agent never completed was sealed
/// as interrupted when its instance ended or its output was lost.
fn result_status(label: Option<&str>) -> ToolItemStatus {
    match label {
        Some("failed") => ToolItemStatus::Failed,
        Some("interrupted") => ToolItemStatus::Cancelled,
        _ => ToolItemStatus::Succeeded,
    }
}

/// The tool step of an external tool call or result. Its arguments or output
/// are the entry's own text.
fn tool_step(
    item: &ExternalTranscriptItem,
    tool_name: String,
    status: ToolItemStatus,
) -> ProviderContextDisplayView {
    ProviderContextDisplayView {
        summary: item
            .display
            .clone()
            .map(tool_display)
            .unwrap_or_else(|| ToolCallDisplayView {
                group: ToolCallDisplayGroup::Other,
                verb: tool_name.clone(),
                target: None,
                detail: None,
            }),
        tool_name,
        status,
        is_error: status == ToolItemStatus::Failed,
        arguments: None,
        output: None,
        error: None,
        duration_ms: item.duration_ms,
    }
}

/// An external agent's committed transcript item as a context entry. The
/// entry id is the item id, which the item's live draft also used. A tool
/// result names its call's item id as `callId`, which is the call entry's
/// own `callId` too, so the agent's reused native call ids never collide.
/// `None` for an item that recorded no content.
async fn agent_entry(
    blobs: &dyn BlobStore,
    run_id: u64,
    item: ExternalTranscriptItem,
) -> Result<Option<ContextEntryView>, AgentApiError> {
    let content = match (&item.text_ref, &item.native_ref) {
        (Some(text), _) => harness::ContentRef::text(text.clone()),
        (None, Some(native)) => harness::ContentRef {
            content_ref: native.clone(),
            media_type: Some("application/json".to_owned()),
            provider_kind: None,
        },
        (None, None) => return Ok(None),
    };
    // Messages and reasoning are complete; tool bodies are bounded previews,
    // as for native entries.
    let (text, text_truncated) = match &item.text_ref {
        Some(reference)
            if matches!(
                item.kind,
                ExternalItemKind::Assistant | ExternalItemKind::Reasoning
            ) =>
        {
            let text = blobs
                .read_text(reference)
                .await
                .map_err(map_blob_store_error)?;
            (Some(text), false)
        }
        Some(reference) => {
            let (text, truncated) = text_prefix(blobs, reference, MAX_INLINE_TEXT_BYTES).await?;
            (Some(text), truncated)
        }
        None => (None, false),
    };
    let tool_name = item
        .title
        .clone()
        .or_else(|| item.display.as_ref().map(|display| display.verb.clone()))
        .unwrap_or_else(|| "Tool call".to_owned());
    let (kind, display) = match item.kind {
        ExternalItemKind::Assistant => (
            ContextEntryKindView::Message {
                role: ContextMessageRoleView::Assistant,
            },
            None,
        ),
        ExternalItemKind::Reasoning => (ContextEntryKindView::ReasoningState, None),
        ExternalItemKind::ToolCall => {
            let status = call_status(item.status.as_deref());
            (
                ContextEntryKindView::ToolCall {
                    call_id: item.item_id.clone(),
                    name: tool_name.clone(),
                },
                Some(tool_step(&item, tool_name, status)),
            )
        }
        ExternalItemKind::ToolResult => {
            let status = result_status(item.status.as_deref());
            (
                ContextEntryKindView::ToolResult {
                    call_id: item
                        .call_item_id
                        .clone()
                        .unwrap_or_else(|| item.item_id.clone()),
                    is_error: status == ToolItemStatus::Failed,
                },
                Some(tool_step(&item, tool_name, status)),
            )
        }
    };
    Ok(Some(ContextEntryView {
        origin: None,
        id: item.item_id,
        key: None,
        kind,
        content: content_ref_to_api(&content),
        preview: None,
        provenance_ref: item.native_ref.map(|reference| reference.to_string()),
        provider_item_id: item.native_id,
        token_estimate: None,
        text,
        text_truncated,
        display,
        citations: Vec::new(),
        source: Some(ContextEntrySourceView::ExternalAgent { run_id: id(run_id) }),
        supersedes: None,
        superseded_by: None,
    }))
}

/// Input that entered the agent's conversation, as the user entries a native
/// session records for run input and steering. Entry ids extend the event's
/// item id with the input's position.
async fn input_entries(
    blobs: &dyn BlobStore,
    seq: EventSeq,
    run_id: u64,
    steering_seq: Option<u64>,
    input: Vec<ContextEntryInput>,
) -> Result<Vec<ContextEntryView>, AgentApiError> {
    let projector = CoreAgentProjector::new(blobs);
    let run_id = RunId::new(run_id);
    let mut entries = Vec::with_capacity(input.len());
    for (index, item) in input.into_iter().enumerate() {
        let input_index = u32::try_from(index)
            .map_err(|_| AgentApiError::internal("external run input has too many entries"))?;
        let source = match steering_seq {
            Some(steering) => ContextEntrySource::Steering {
                run_id,
                steering_id: SteeringId::new(steering),
                input_index,
            },
            None => ContextEntrySource::RunInput {
                run_id,
                input_index,
            },
        };
        let entry = item.commit(ContextEntryId::new(seq.as_u64()), None, source, None);
        let mut view = projector.project_context_entry(&entry, None).await?;
        view.id = format!("{}_{index}", api_item_id(entry.entry_id));
        entries.push(view);
    }
    Ok(entries)
}

/// The entries a content event commits, or `None` for any other event.
async fn content_entries(
    blobs: &dyn BlobStore,
    seq: EventSeq,
    event: ExternalEvent,
) -> Result<Option<Vec<ContextEntryView>>, AgentApiError> {
    Ok(Some(match event {
        ExternalEvent::TranscriptItemCommitted { run_id, item, .. } => {
            agent_entry(blobs, run_id, item)
                .await?
                .into_iter()
                .collect()
        }
        ExternalEvent::InputCommitted {
            run_id,
            steering_seq,
            input,
        } => input_entries(blobs, seq, run_id, steering_seq, input).await?,
        _ => return Ok(None),
    }))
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
        event @ (ExternalEvent::TranscriptItemCommitted { .. }
        | ExternalEvent::InputCommitted { .. }) => SessionEventKindView::ExternalEntriesCommitted {
            entries: content_entries(blobs, entry.position.seq, event)
                .await?
                .unwrap_or_default(),
        },
        ExternalEvent::Opened {
            environment_id,
            agent_id,
            driver,
            cwd,
        } => SessionEventKindView::ExternalSessionOpened {
            environment_id,
            agent_id,
            driver,
            directory: cwd,
        },
        ExternalEvent::ConfigChanged { revision, .. } => {
            SessionEventKindView::SessionConfigChanged {
                model: None,
                revision,
                environment_id: None,
                origin: None,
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
                steering_id: api_steering_id(SteeringId::new(entry.position.seq.as_u64())),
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
        ExternalEvent::RunFailed {
            run_id,
            reason,
            failure,
        } => SessionEventKindView::RunFailed {
            run_id: id(run_id),
            kind: failure_kind(failure),
            message: reason,
            entry_ids: Vec::new(),
        },
        ExternalEvent::ConversationLost { reason } => {
            SessionEventKindView::ExternalConversationLost { reason }
        }
        ExternalEvent::RunInterrupted { run_id, reason } => SessionEventKindView::RunFailed {
            run_id: id(run_id),
            kind: RunFailureKindView::AgentInterrupted,
            message: reason,
            entry_ids: Vec::new(),
        },
        ExternalEvent::RunCancelled { run_id } => SessionEventKindView::RunCancelled {
            run_id: id(run_id),
            requested_by: None,
        },
        ExternalEvent::InteractionRequested {
            run_id,
            interaction_id,
            kind,
            blocking,
            subject,
            options,
            fields,
        } => SessionEventKindView::InteractionRequested {
            run_id: id(run_id),
            interaction: interaction_view(
                run_id,
                interaction_id,
                kind,
                blocking,
                subject,
                &options,
                &fields,
                entry.observed_at_ms,
            ),
        },
        ExternalEvent::InteractionExpired {
            run_id,
            interaction_id,
        } => SessionEventKindView::InteractionExpired {
            run_id: id(run_id),
            interaction_id,
        },
        ExternalEvent::InteractionResponded {
            run_id,
            interaction_id,
            action,
            values,
            note,
            responded_by,
            ..
        } => SessionEventKindView::InteractionResponded {
            run_id: id(run_id),
            interaction_id,
            action: interaction_action_to_api(action),
            values: interaction_values_to_api(&values),
            note,
            responded_by: attribution(responded_by.as_ref()),
        },
        ExternalEvent::InstanceStarted { instance_id } => {
            diagnostic(instance_id, ExternalAgentDiagnosticView::InstanceStarted)
        }
        ExternalEvent::InstanceStopped { instance_id } => {
            diagnostic(instance_id, ExternalAgentDiagnosticView::InstanceStopped)
        }
        ExternalEvent::InstanceLost {
            instance_id,
            reason,
        } => diagnostic(
            instance_id,
            ExternalAgentDiagnosticView::InstanceLost { reason },
        ),
        ExternalEvent::CapabilitiesNegotiated {
            instance_id,
            load_session,
            supports_steering,
        } => diagnostic(
            instance_id,
            ExternalAgentDiagnosticView::CapabilitiesNegotiated {
                load_session,
                supports_steering,
            },
        ),
        ExternalEvent::ConversationBound {
            instance_id,
            conversation_id,
            restored,
        } => diagnostic(
            instance_id,
            ExternalAgentDiagnosticView::ConversationBound {
                conversation_id,
                restored,
            },
        ),
        ExternalEvent::CommandDispatched {
            instance_id,
            operation_id,
            agent_messages,
            ..
        } => diagnostic(
            instance_id,
            ExternalAgentDiagnosticView::CommandDispatched {
                operation_id,
                agent_message_warning: agent_messages.as_ref().and_then(|notes| notes.warning()),
            },
        ),
        ExternalEvent::Gap {
            instance_id,
            from,
            through,
            ..
        } => diagnostic(
            instance_id,
            ExternalAgentDiagnosticView::JournalGap { from, through },
        ),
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
    /// Open interactions this run raised, with whether each one blocks it.
    pending: BTreeMap<String, (bool, InteractionView)>,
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
            ExternalEvent::RunFailed {
                reason, failure, ..
            } => {
                run.status = ApiRunStatus::Failed;
                run.failure = Some(api::RunFailureView {
                    kind: failure_kind(failure),
                    message: reason,
                    message_truncated: false,
                    entry_ids: Vec::new(),
                });
            }
            ExternalEvent::RunInterrupted { reason, .. } => {
                run.status = ApiRunStatus::Failed;
                run.failure = Some(api::RunFailureView {
                    kind: RunFailureKindView::AgentInterrupted,
                    message: reason,
                    message_truncated: false,
                    entry_ids: Vec::new(),
                });
            }
            ExternalEvent::InteractionRequested {
                interaction_id,
                kind,
                blocking,
                subject,
                options,
                fields,
                ..
            } => {
                run.pending.insert(
                    interaction_id.clone(),
                    (
                        blocking,
                        interaction_view(
                            run_id,
                            interaction_id,
                            kind,
                            blocking,
                            subject,
                            &options,
                            &fields,
                            at,
                        ),
                    ),
                );
                if blocking && run.status == ApiRunStatus::Running {
                    run.status = ApiRunStatus::Parked;
                }
            }
            ExternalEvent::InteractionResponded { interaction_id, .. }
            | ExternalEvent::InteractionExpired { interaction_id, .. } => {
                run.pending.remove(&interaction_id);
                if run.status == ApiRunStatus::Parked
                    && !run.pending.values().any(|(blocking, _)| *blocking)
                {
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
            // A non-blocking interaction stays open after its run ends.
            run.pending.retain(|_, (blocking, _)| !*blocking);
        }
    }
    Ok(runs)
}

impl ExternalRun {
    /// Open interactions this run raised, oldest first.
    pub fn pending_interactions(&self) -> impl Iterator<Item = InteractionView> + '_ {
        let mut views = self
            .pending
            .values()
            .map(|(_, view)| view.clone())
            .collect::<Vec<_>>();
        views.sort_by_key(|view| {
            view.interaction_id
                .strip_prefix("interaction_")
                .and_then(|number| number.parse::<u64>().ok())
                .unwrap_or(u64::MAX)
        });
        views.into_iter()
    }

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
            pending_interactions: self.pending_interactions().collect(),
            failure: self.failure.clone(),
        })
    }

    /// The run with its conversation entries, as native run detail lists
    /// them. External runs have no turns, so no tool batches: each tool call
    /// and result entry carries its own step in `display`. The agent reports
    /// no usage.
    pub async fn detail(
        &self,
        sessions: &dyn SessionStore,
        blobs: &dyn BlobStore,
        record: &SessionRecord,
    ) -> Result<RunView, AgentApiError> {
        let (events, earlier_events_omitted) = self.content_events(sessions, record).await?;
        let mut entries = Vec::new();
        for entry in &events {
            entries.extend(
                content_entries(blobs, entry.position.seq, decode(entry)?)
                    .await?
                    .unwrap_or_default(),
            );
        }
        let output_text = match &self.output {
            Some(reference) => Some(
                blobs
                    .read_text(reference)
                    .await
                    .map_err(map_blob_store_error)?,
            ),
            None => None,
        };
        Ok(RunView {
            id: id(self.run_id),
            status: self.status,
            output: self
                .output
                .clone()
                .map(|blob| content_ref_to_api(&harness::ContentRef::text(blob))),
            output_text,
            started_at_ms: self.started_ms,
            finished_at_ms: self.finished_ms,
            source: RunViewSource::Input {
                items: CoreAgentProjector::new(blobs)
                    .project_input_entries(self.source.input())
                    .await?,
            },
            entries,
            tool_batches: Vec::new(),
            usage: None,
            pending_interactions: self.pending_interactions().collect(),
            failure: self.failure.clone(),
            earlier_events_omitted,
            model_facts: None,
        })
    }

    /// The run's content events in log order: its own input, which opens the
    /// run, then at most `MAX_RUN_DETAIL_EVENTS` of the most recent others.
    /// Also returns whether the window let earlier ones go.
    async fn content_events(
        &self,
        sessions: &dyn SessionStore,
        record: &SessionRecord,
    ) -> Result<(Vec<StoredSessionEntry>, bool), AgentApiError> {
        let through = self
            .end
            .or_else(|| record.head.as_ref().map(|head| head.seq))
            .unwrap_or(self.start);
        let run = self.run_id.to_string();
        let mut opening = None;
        let mut recent = VecDeque::new();
        let mut omitted = false;
        let mut after = self.start;
        while after < through {
            let page = sessions
                .read_range(ReadSessionEventRange {
                    session_id: record.session_id.clone(),
                    after,
                    through,
                    limit: RUN_EVENT_PAGE,
                })
                .await
                .map_err(map_session_store_error)?;
            for entry in page.entries {
                let content = matches!(
                    entry.event.kind.as_str(),
                    kind::INPUT_COMMITTED | kind::TRANSCRIPT_ITEM_COMMITTED
                );
                if !content || entry.joins.get("run_id") != Some(&run) {
                    continue;
                }
                if opening.is_none()
                    && recent.is_empty()
                    && entry.event.kind == kind::INPUT_COMMITTED
                {
                    opening = Some(entry);
                    continue;
                }
                if recent.len() == MAX_RUN_DETAIL_EVENTS {
                    recent.pop_front();
                    omitted = true;
                }
                recent.push_back(entry);
            }
            match page.next_after {
                Some(next_after) if !page.complete => after = next_after,
                _ => break,
            }
        }
        Ok((opening.into_iter().chain(recent).collect(), omitted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::storage::{
        AppendSessionEvents, CreateSession, InMemoryBlobStore, InMemorySessionStore, SessionEngine,
    };

    fn stored(seq: u64, event: &ExternalEvent) -> StoredSessionEntry {
        let raw = event.uncommitted(1).unwrap();
        StoredSessionEntry {
            position: harness::SessionPosition {
                seq: EventSeq::new(seq),
            },
            observed_at_ms: 1,
            joins: raw.joins,
            event: raw.event,
        }
    }

    fn item(item_id: &str, kind: ExternalItemKind) -> ExternalTranscriptItem {
        ExternalTranscriptItem {
            duration_ms: None,
            item_id: item_id.into(),
            kind,
            text_ref: None,
            native_ref: None,
            call_item_id: None,
            native_id: None,
            title: None,
            status: None,
            display: None,
        }
    }

    fn user_input(content: &BlobRef) -> ContextEntryInput {
        ContextEntryInput {
            origin: Some("user:ada".into()),
            kind: ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            content: harness::ContentRef::text(content.clone()),
            preview: None,
            provenance_ref: None,
            token_estimate: None,
        }
    }

    async fn entries_of(
        blobs: &dyn BlobStore,
        seq: u64,
        event: &ExternalEvent,
    ) -> Vec<ContextEntryView> {
        let view = project_entry(blobs, &SessionId::new("s"), &stored(seq, event))
            .await
            .unwrap();
        let SessionEventKindView::ExternalEntriesCommitted { entries } = view.kind else {
            panic!("expected committed external entries")
        };
        entries
    }

    #[tokio::test(flavor = "current_thread")]
    async fn accepted_external_notes_keep_their_sender_and_log_identity() {
        let blobs = InMemoryBlobStore::new();
        let content_ref = blobs.put_bytes(b"a finding".to_vec()).await.unwrap();
        for seq in [8, 30] {
            let key = format!("runtime.agent_message.{seq}");
            let event = ExternalEvent::AgentMessageAccepted {
                key: harness::ContextEntryKey::new(&key),
                entry: ContextEntryInput {
                    origin: Some("agent:sender".into()),
                    ..user_input(&content_ref)
                },
            };
            let view = project_entry(&blobs, &SessionId::new("recipient"), &stored(seq, &event))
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
            identity: None,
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
            let event = ExternalEvent::CommandDispatched {
                submission_id: None,
                steering_input: None,
                run_id: Some(1),
                instance_id: "instance".into(),
                operation_id: "prompt".into(),
                agent_messages: notes,
            };
            let view = project_entry(&blobs, &SessionId::new("session"), &stored(9, &event))
                .await
                .unwrap();
            assert_eq!(view.joins.run_id.as_deref(), Some("run_1"));
            let SessionEventKindView::ExternalAgentDiagnostic {
                instance_id,
                diagnostic:
                    ExternalAgentDiagnosticView::CommandDispatched {
                        agent_message_warning,
                        ..
                    },
            } = view.kind
            else {
                panic!("expected a command dispatch diagnostic")
            };
            assert_eq!(instance_id, "instance");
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
    async fn instance_plumbing_projects_as_one_diagnostic_kind() {
        let blobs = InMemoryBlobStore::new();
        let cases = [
            (
                ExternalEvent::InstanceStarted {
                    instance_id: "i".into(),
                },
                ExternalAgentDiagnosticView::InstanceStarted,
            ),
            (
                ExternalEvent::InstanceLost {
                    instance_id: "i".into(),
                    reason: "exited".into(),
                },
                ExternalAgentDiagnosticView::InstanceLost {
                    reason: "exited".into(),
                },
            ),
            (
                ExternalEvent::Gap {
                    run_id: Some(1),
                    instance_id: "i".into(),
                    from: 4,
                    through: 6,
                },
                ExternalAgentDiagnosticView::JournalGap {
                    from: 4,
                    through: 6,
                },
            ),
        ];
        for (event, expected) in cases {
            let view = project_entry(&blobs, &SessionId::new("s"), &stored(2, &event))
                .await
                .unwrap();
            assert_eq!(
                view.kind,
                SessionEventKindView::ExternalAgentDiagnostic {
                    instance_id: "i".into(),
                    diagnostic: expected,
                }
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_lost_conversation_is_a_typed_run_failure_and_a_session_event() {
        let blobs = InMemoryBlobStore::new();
        let failed = ExternalEvent::RunFailed {
            run_id: 1,
            reason: "the environment was reset".into(),
            failure: ExternalRunFailure::ConversationLost,
        };
        let view = project_entry(&blobs, &SessionId::new("s"), &stored(3, &failed))
            .await
            .unwrap();
        assert!(matches!(
            view.kind,
            SessionEventKindView::RunFailed {
                kind: RunFailureKindView::ConversationLost,
                ..
            }
        ));
        let lost = ExternalEvent::ConversationLost {
            reason: "the environment was reset".into(),
        };
        let view = project_entry(&blobs, &SessionId::new("s"), &stored(4, &lost))
            .await
            .unwrap();
        assert_eq!(
            view.kind,
            SessionEventKindView::ExternalConversationLost {
                reason: "the environment was reset".into()
            }
        );
        let accepted = ExternalEvent::RunAccepted {
            steering_target: None,
            run_id: 1,
            submission_id: None,
            source: RunSource::Input { input: vec![] },
            requested_by: None,
            notify_on_terminal: vec![],
        };
        let runs = external_runs(&[stored(1, &accepted), stored(3, &failed)]).unwrap();
        let failure = runs[&1].failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKindView::ConversationLost);
    }

    #[test]
    fn only_a_blocking_interaction_parks_its_run_and_a_question_outlives_it() {
        let request = |id: &str, kind, blocking| ExternalEvent::InteractionRequested {
            run_id: 1,
            interaction_id: id.into(),
            kind,
            blocking,
            subject: "Which pattern?".into(),
            options: vec![],
            fields: vec![harness::InteractionField {
                id: "pattern".into(),
                title: None,
                description: None,
                required: false,
                input: harness::InteractionFieldInput::Text { max_length: None },
            }],
        };
        let events = [
            ExternalEvent::RunAccepted {
                steering_target: None,
                run_id: 1,
                submission_id: None,
                source: RunSource::Input { input: vec![] },
                requested_by: None,
                notify_on_terminal: vec![],
            },
            ExternalEvent::RunStarted { run_id: 1 },
            request("interaction_1", harness::InteractionKind::Input, false),
        ];
        let entries = events
            .iter()
            .enumerate()
            .map(|(index, event)| stored(index as u64 + 1, event))
            .collect::<Vec<_>>();
        let runs = external_runs(&entries).unwrap();
        assert_eq!(
            runs[&1].status,
            ApiRunStatus::Running,
            "a question holds nothing"
        );

        let permission = request("interaction_2", harness::InteractionKind::Approval, true);
        let completed = ExternalEvent::RunCompleted {
            run_id: 1,
            output_ref: None,
            stop_reason: "end_turn".into(),
        };
        let mut all = entries.clone();
        all.push(stored(4, &permission));
        let runs = external_runs(&all).unwrap();
        assert_eq!(runs[&1].status, ApiRunStatus::Parked);
        all.push(stored(5, &completed));
        let runs = external_runs(&all).unwrap();
        let open = runs[&1].pending_interactions().collect::<Vec<_>>();
        assert_eq!(open.len(), 1, "the permission expired with its run");
        assert_eq!(open[0].interaction_id, "interaction_1");
        assert!(!open[0].blocking);
        assert_eq!(
            open[0].subject,
            InteractionSubjectView::Question {
                message: "Which pattern?".into()
            }
        );
        assert_eq!(open[0].fields[0].id, "pattern");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn messages_reopen_in_full_and_tool_bodies_have_utf8_previews() {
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
                instance_id: "i".into(),
                item: ExternalTranscriptItem {
                    text_ref: Some(reference.clone()),
                    call_item_id: None,
                    native_id: Some("native".into()),
                    ..item("i-3-result", kind)
                },
            };
            let [entry] = entries_of(&blobs, 1, &event).await.try_into().unwrap();
            assert_eq!(entry.id, "i-3-result");
            assert_eq!(entry.provider_item_id.as_deref(), Some("native"));
            assert_eq!(entry.content.blob_ref, reference.as_str());
            assert_eq!(
                entry.source,
                Some(ContextEntrySourceView::ExternalAgent {
                    run_id: "run_1".into()
                })
            );
            if kind == ExternalItemKind::ToolResult {
                assert!(entry.text_truncated);
                let prefix = &long[..long.floor_char_boundary(MAX_INLINE_TEXT_BYTES)];
                assert_eq!(entry.text, Some(format!("{prefix}…")));
            } else {
                assert!(!entry.text_truncated);
                assert_eq!(entry.text.as_deref(), Some(long.as_str()));
                assert!(entry.display.is_none());
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn text_items_use_the_native_entry_kinds() {
        let blobs = InMemoryBlobStore::new();
        let text = blobs.put_bytes(b"thinking".to_vec()).await.unwrap();
        for (kind, expected) in [
            (
                ExternalItemKind::Assistant,
                ContextEntryKindView::Message {
                    role: ContextMessageRoleView::Assistant,
                },
            ),
            (
                ExternalItemKind::Reasoning,
                ContextEntryKindView::ReasoningState,
            ),
        ] {
            let event = ExternalEvent::TranscriptItemCommitted {
                run_id: 2,
                instance_id: "i".into(),
                item: ExternalTranscriptItem {
                    text_ref: Some(text.clone()),
                    ..item("i-1-text", kind)
                },
            };
            let [entry] = entries_of(&blobs, 5, &event).await.try_into().unwrap();
            assert_eq!(entry.kind, expected);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_tool_result_names_its_call_entry_and_carries_the_final_step() {
        let blobs = InMemoryBlobStore::new();
        let arguments = blobs
            .put_bytes(br#"{"command":"cargo test"}"#.to_vec())
            .await
            .unwrap();
        let native = blobs
            .put_bytes(br#"{"toolCallId":"t1"}"#.to_vec())
            .await
            .unwrap();
        let display = harness::external::ExternalToolDisplay {
            group: harness::external::ExternalToolGroup::Execute,
            verb: "Run".into(),
            target: Some("cargo test".into()),
        };
        let call = ExternalEvent::TranscriptItemCommitted {
            run_id: 1,
            instance_id: "i".into(),
            item: ExternalTranscriptItem {
                text_ref: Some(arguments),
                native_ref: Some(native.clone()),
                native_id: Some("t1".into()),
                title: Some("Run tests".into()),
                status: Some("pending".into()),
                display: Some(display.clone()),
                ..item("i-4-call", ExternalItemKind::ToolCall)
            },
        };
        let [call] = entries_of(&blobs, 7, &call).await.try_into().unwrap();
        assert_eq!(
            call.kind,
            ContextEntryKindView::ToolCall {
                call_id: "i-4-call".into(),
                name: "Run tests".into(),
            }
        );
        assert_eq!(call.text.as_deref(), Some(r#"{"command":"cargo test"}"#));
        assert_eq!(call.provenance_ref.as_deref(), Some(native.as_str()));
        let step = call.display.expect("tool step");
        assert_eq!(step.status, ToolItemStatus::Running);
        assert_eq!(step.summary.target.as_deref(), Some("cargo test"));

        for (label, status, is_error) in [
            (Some("completed"), ToolItemStatus::Succeeded, false),
            (Some("failed"), ToolItemStatus::Failed, true),
            (Some("interrupted"), ToolItemStatus::Cancelled, false),
        ] {
            let result = ExternalEvent::TranscriptItemCommitted {
                run_id: 1,
                instance_id: "i".into(),
                item: ExternalTranscriptItem {
                    native_ref: Some(native.clone()),
                    // The fold records the call; the projection never parses ids.
                    call_item_id: Some("i-4-call".into()),
                    native_id: Some("t1".into()),
                    status: label.map(Into::into),
                    duration_ms: Some(42),
                    display: Some(display.clone()),
                    ..item("i-4-result", ExternalItemKind::ToolResult)
                },
            };
            let [result] = entries_of(&blobs, 9, &result).await.try_into().unwrap();
            assert_eq!(
                result.kind,
                ContextEntryKindView::ToolResult {
                    call_id: "i-4-call".into(),
                    is_error,
                }
            );
            // A result without output keeps its native record as content.
            assert_eq!(result.content.blob_ref, native.as_str());
            assert!(result.text.is_none());
            let step = result.display.expect("tool step");
            assert_eq!(step.status, status);
            assert_eq!(step.is_error, is_error);
            assert_eq!(step.duration_ms, Some(42));
            assert_eq!(step.tool_name, "Run");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn committed_input_projects_as_run_input_and_steering_entries() {
        let blobs = InMemoryBlobStore::new();
        let first = blobs.put_bytes(b"fix the build".to_vec()).await.unwrap();
        let second = blobs.put_bytes(b"and the docs".to_vec()).await.unwrap();
        let input = ExternalEvent::InputCommitted {
            run_id: 3,
            steering_seq: None,
            input: vec![user_input(&first), user_input(&second)],
        };
        let entries = entries_of(&blobs, 11, &input).await;
        assert_eq!(
            entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["item_11_0", "item_11_1"]
        );
        assert_eq!(entries[1].text.as_deref(), Some("and the docs"));
        assert_eq!(entries[1].origin.as_deref(), Some("user:ada"));
        assert_eq!(
            entries[1].source,
            Some(ContextEntrySourceView::RunInput {
                run_id: "run_3".into(),
                input_index: 1,
            })
        );
        let steering = ExternalEvent::InputCommitted {
            run_id: 3,
            steering_seq: Some(20),
            input: vec![user_input(&first)],
        };
        let [entry] = entries_of(&blobs, 21, &steering).await.try_into().unwrap();
        assert_eq!(
            entry.source,
            Some(ContextEntrySourceView::Steering {
                run_id: "run_3".into(),
                steering_id: api_steering_id(SteeringId::new(20)),
                input_index: 0,
            })
        );
        assert_eq!(
            entry.kind,
            ContextEntryKindView::Message {
                role: ContextMessageRoleView::User
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn detail_lists_the_runs_entries_and_reads_only_the_recorded_output() {
        let sessions = InMemorySessionStore::new();
        let blobs = InMemoryBlobStore::new();
        let session_id = SessionId::new("assistant-messages");
        let mut record = sessions
            .create_session_with_engine(
                CreateSession {
                    session_id: session_id.clone(),
                    display_name: None,
                    display_name_source: None,
                    metadata: Default::default(),
                    origin: None,
                    created_at_ms: 1,
                    delete_after_close_ms: None,
                },
                SessionEngine::External,
            )
            .await
            .unwrap();
        let prompt = blobs.put_bytes(b"hello".to_vec()).await.unwrap();
        let reply = blobs.put_bytes(b"reply".to_vec()).await.unwrap();
        let committed =
            |run_id, item_id: &str, text: &BlobRef| ExternalEvent::TranscriptItemCommitted {
                run_id,
                instance_id: "i".into(),
                item: ExternalTranscriptItem {
                    text_ref: Some(text.clone()),
                    ..item(item_id, ExternalItemKind::Assistant)
                },
            };
        let accepted = |run_id| ExternalEvent::RunAccepted {
            steering_target: None,
            run_id,
            submission_id: None,
            source: RunSource::Input {
                input: vec![user_input(&prompt)],
            },
            requested_by: None,
            notify_on_terminal: vec![],
        };
        let events = [
            accepted(1),
            accepted(2),
            ExternalEvent::RunStarted { run_id: 1 },
            ExternalEvent::InputCommitted {
                run_id: 1,
                steering_seq: None,
                input: vec![user_input(&prompt)],
            },
            committed(1, "i-1-text", &reply),
            ExternalEvent::Gap {
                run_id: Some(1),
                instance_id: "i".into(),
                from: 2,
                through: 2,
            },
        ];
        let entries = sessions
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events: events.iter().map(|e| e.uncommitted(1).unwrap()).collect(),
            })
            .await
            .unwrap()
            .entries;
        record.head = Some(entries.last().unwrap().position.clone());
        let runs = external_runs(&entries).unwrap();
        let queued = runs[&2].detail(&sessions, &blobs, &record).await.unwrap();
        assert!(queued.entries.is_empty());
        let detail = runs[&1].detail(&sessions, &blobs, &record).await.unwrap();
        assert_eq!(
            detail
                .entries
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            ["item_4_0", "i-1-text"]
        );
        assert!(detail.tool_batches.is_empty());
        assert!(detail.output_text.is_none());
        assert!(!detail.earlier_events_omitted);

        let completed = sessions
            .append(AppendSessionEvents {
                session_id,
                expected_head: record.head.clone(),
                events: vec![
                    ExternalEvent::RunCompleted {
                        run_id: 1,
                        stop_reason: "end_turn".into(),
                        output_ref: Some(reply),
                    }
                    .uncommitted(1)
                    .unwrap(),
                ],
            })
            .await
            .unwrap()
            .entries;
        let all: Vec<_> = entries.into_iter().chain(completed).collect();
        record.head = Some(all.last().unwrap().position.clone());
        let run = external_runs(&all).unwrap().remove(&1).unwrap();
        let detail = run.detail(&sessions, &blobs, &record).await.unwrap();
        assert_eq!(detail.output_text.as_deref(), Some("reply"));
        assert!(detail.output.is_some());
        assert_eq!(detail.entries.len(), 2);
    }
}
