//! Projection helpers from CoreAgent's committed log to `api` views.
//!
//! This crate is the explicit bridge between reducer internals and the stable
//! client-facing API. It does not admit commands or execute side effects beyond
//! reading blob-backed text needed to materialize views.

use std::collections::{BTreeMap, BTreeSet};

use api::{
    ActiveToolsView, AgentApiError, BoundWorkflowToolDispatchInput, ContextEntryInputView,
    ContextEntryKindView, ContextEntrySourceView, ContextEntryView, ContextMessageRoleView,
    ContextView, EventCursor, EventJoinsView, InputItem, InteractionSubjectView, InteractionView,
    LlmUsageView, MediaKind, ModelConfig, ProviderContextDisplayView,
    ProviderNativeToolExecutionView, RunAcceptedSourceView, RunFailureKindView,
    RunStatus as ApiRunStatus, RunSummarySourceView, RunSummaryView, RunView, RunViewSource,
    SessionEventKindView, SessionEventView, SessionIntegrationInput, SessionIntegrationView,
    SessionRetentionView, SessionView, TokenEstimateQualityView, TokenEstimateView, ToolBatchView,
    ToolCallDisplayGroup, ToolCallDisplayView, ToolCallEventView, ToolCallMediaView, ToolCallView,
    ToolEffectView, ToolItemStatus, ToolKindView, ToolParallelismView, ToolView,
    WorkflowEndpointInput, WorkflowStartRefInput, WorkflowToolCompletionInput,
    WorkflowToolCompletionKeySourceInput, WorkflowToolDeclarationInput,
    WorkflowToolDefinitionInput, WorkflowToolKindInput, WorkflowToolSpecInput,
    WorkflowToolTargetInput,
};
use futures_util::future::try_join_all;
use harness::{
    CompactionPolicy, ContextCompactionStatus, ContextCompactionTrigger, ContextEntry,
    ContextEntryId, ContextEntryInput, ContextEntryKind, ContextEntrySource, ContextEvent,
    ContextMessageRole, ContextRemovalReason, CoreAgentCodec, CoreAgentEntry, CoreAgentEvent,
    CoreAgentJoins, CoreAgentLifecycleEvent, CoreAgentState, CoreAgentStatus, EventSeq,
    LlmGenerationStatus, ModelSelection, ObservedToolCall, ProviderApiKind, RunEvent, RunFailure,
    RunFailureKind, RunId, RunSource, RunStatus, SessionConfig, SessionId, SteeringId, ToolBatchId,
    ToolCallStatus, ToolConfigEvent, ToolEvent, ToolKind, ToolParallelism, ToolSpec, TurnEvent,
    TurnId,
    storage::{BlobStore, BlobStoreError, SessionRecord, SessionStoreError, StoredSessionEntry},
};
use llm_clients::content::{
    ANTHROPIC_MESSAGES_SERVER_TOOL_RESULT_PROVIDER_KIND,
    ANTHROPIC_MESSAGES_SERVER_TOOL_USE_PROVIDER_KIND, ANTHROPIC_MESSAGES_TEXT_BLOCKS_PROVIDER_KIND,
    OPENAI_RESPONSES_MCP_CALL_PROVIDER_KIND, OPENAI_RESPONSES_MESSAGE_PROVIDER_KIND,
    OPENAI_RESPONSES_WEB_SEARCH_CALL_PROVIDER_KIND,
};
use serde_json::Value;

mod content;
pub mod external;
mod interactions;
pub use content::{content_ref_to_api, project_content_text};
pub use interactions::*;

/// Project a single log position with the codec chosen at session creation.
pub async fn project_stored_entry(
    blobs: &dyn BlobStore,
    engine: harness::storage::SessionEngine,
    session_id: &SessionId,
    entry: &StoredSessionEntry,
) -> Result<SessionEventView, AgentApiError> {
    match engine {
        harness::storage::SessionEngine::Core => {
            CoreAgentProjector::new(blobs)
                .project_entry(session_id, &decode_stored_entry(&CoreAgentCodec, entry)?)
                .await
        }
        harness::storage::SessionEngine::External => {
            external::project_entry(blobs, session_id, entry).await
        }
    }
}

pub const DEFAULT_EVENT_PAGE_LIMIT: u32 = 128;
pub const MAX_EVENT_PAGE_LIMIT: u32 = 512;
const MAX_INLINE_TEXT_BYTES: usize = 4_096;
/// Bound on what a run summary quotes from its input and its failure.
const RUN_SUMMARY_PREVIEW_BYTES: usize = 512;

pub struct ProjectSession<'a> {
    pub session_id: &'a SessionId,
    pub state: &'a CoreAgentState,
    pub record: &'a SessionRecord,
    pub retention: &'a SessionRetentionView,
    pub access: &'a api::ResourceAccessSummary,
    pub chosen: Option<ChosenConfig>,
    pub run_limit: usize,
    pub run_cursor: Option<RunId>,
}

/// What somebody chose for a session. It is in the database and not in the session's log, so
/// the caller reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChosenConfig {
    /// Goes up with every change of the choice.
    pub revision: u64,
    pub profile: Option<api::SessionProfile>,
    pub config: Option<api::AgentConfig>,
    pub environment: Option<api::SessionEnvironment>,
    pub start_model: ModelConfig,
    pub status: api::SessionConfigStatus,
}

pub struct ProjectRun<'a> {
    /// Current session state, including interactions outside the run's event page.
    pub state: &'a CoreAgentState,
    pub entries: &'a [CoreAgentEntry],
    pub run_id: RunId,
    pub status: ApiRunStatus,
    pub output: Option<&'a harness::ContentRef>,
    pub source: &'a RunSource,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    pub usage: Option<&'a harness::LlmUsage>,
    pub failure: Option<&'a RunFailure>,
    pub earlier_events_omitted: bool,
}

pub struct CoreAgentProjector<'a> {
    blobs: &'a dyn BlobStore,
}

/// One run in reducer state, whichever queue bucket holds it.
#[derive(Clone, Copy)]
pub enum RunStateRef<'a> {
    Finished(&'a harness::RunRecord),
    Active(&'a harness::ActiveRun),
    Queued(&'a harness::AcceptedRun),
}

impl RunStateRef<'_> {
    fn id(&self) -> RunId {
        match self {
            Self::Finished(run) => run.run_id,
            Self::Active(run) => run.run_id,
            Self::Queued(run) => run.run_id,
        }
    }
}

impl<'a> CoreAgentProjector<'a> {
    pub fn new(blobs: &'a dyn BlobStore) -> Self {
        Self { blobs }
    }

    pub async fn project_session(
        &self,
        params: ProjectSession<'_>,
    ) -> Result<(SessionView, Option<api::RunId>, bool), AgentApiError> {
        let (runs, next_run_cursor, has_older_runs) = self
            .project_run_summaries(params.state, &[], params.run_cursor, params.run_limit)
            .await?;
        let active_run = self.project_active_run_summary(params.state).await?;

        let mut session = SessionView {
            external: None,
            supports_steering: true,
            // Store facts only: session/read adds what Temporal says.
            execution_failure: None,
            access: params.access.clone(),
            id: params.session_id.as_str().to_owned(),
            display_name: params.record.display_name.clone(),
            display_name_source: params
                .record
                .display_name_source
                .map(display_name_source_to_api),
            metadata: params.record.metadata.clone(),
            lifecycle_status: session_lifecycle_status(params.state),
            activity: session_activity(params.state),
            closed_at_ms: params.record.closed_at_ms,
            retention: params.retention.clone(),
            lifecycle_controlled: params.record.lifecycle_controlled,
            config_revision: 0,
            profile: None,
            config: None,
            environment: None,
            start_model: None,
            config_status: None,
            active_config: params
                .state
                .lifecycle
                .config
                .as_ref()
                .map(active_config_to_api),
            created_at_ms: params.record.created_at_ms,
            updated_at_ms: params.record.updated_at_ms,
            runs,
            active_run,
            pending_interactions: self.open_interactions(params.state, None).await?,
            active_context: {
                let mut context = self
                    .project_context_state(
                        params.state.context.revision,
                        &params.state.context.entries,
                    )
                    .await?;
                context.compaction = context_compaction_to_api(params.state);
                context
            },
            active_tools: active_tools_to_api(
                params.state.tooling.revision,
                &params.state.tooling.tools,
            ),
            integration: session_integration_to_api(params.state),
            origin: params
                .record
                .origin
                .as_ref()
                .map(session_origin_to_api)
                .transpose()?,
        };
        if let Some(chosen) = params.chosen {
            session.config_revision = chosen.revision;
            session.profile = chosen.profile;
            session.config = chosen.config;
            session.environment = chosen.environment;
            session.start_model = Some(chosen.start_model);
            session.config_status = Some(chosen.status);
        }
        Ok((session, next_run_cursor, has_older_runs))
    }

    /// Project one newest-first keyset page from reducer state and any `pruned` records
    /// read back from the log. Those need to reach one run past the page, so that
    /// `has_older_runs` stays true across the boundary between the two sources.
    pub async fn project_run_summaries(
        &self,
        state: &CoreAgentState,
        pruned: &[harness::RunRecord],
        cursor: Option<RunId>,
        limit: usize,
    ) -> Result<(Vec<RunSummaryView>, Option<api::RunId>, bool), AgentApiError> {
        let mut candidates = state
            .runs
            .finished
            .iter()
            .map(RunStateRef::Finished)
            .chain(state.runs.active.iter().map(RunStateRef::Active))
            .chain(state.runs.queued.iter().map(RunStateRef::Queued))
            .chain(
                pruned
                    .iter()
                    .filter(|run| state.runs.is_pruned(run.run_id))
                    .map(RunStateRef::Finished),
            )
            .filter(|run| cursor.is_none_or(|cursor| run.id() < cursor))
            .collect::<Vec<_>>();
        candidates.sort_by_key(|run| std::cmp::Reverse(run.id()));
        let has_older_runs = candidates.len() > limit;
        candidates.truncate(limit);
        let runs_with_ids =
            try_join_all(candidates.into_iter().map(|run| async move {
                Ok((run.id(), self.run_state_summary(state, run).await?))
            }))
            .await?;
        let last_run_id = runs_with_ids.last().map(|(id, _)| *id);
        let runs = runs_with_ids
            .into_iter()
            .map(|(_, summary)| summary)
            .collect();
        let next_cursor = has_older_runs
            .then(|| api_run_id(last_run_id.expect("older runs imply a non-empty page")));
        Ok((runs, next_cursor, has_older_runs))
    }

    /// One run's summary wherever it is held: in state, or among `pruned` records read
    /// back from the log.
    pub async fn project_run_summary(
        &self,
        state: &CoreAgentState,
        pruned: Option<&harness::RunRecord>,
        run_id: RunId,
    ) -> Result<Option<RunSummaryView>, AgentApiError> {
        let run = state
            .runs
            .finished
            .iter()
            .find(|run| run.run_id == run_id)
            .map(RunStateRef::Finished)
            .or_else(|| {
                state
                    .runs
                    .active
                    .iter()
                    .find(|run| run.run_id == run_id)
                    .map(RunStateRef::Active)
            })
            .or_else(|| {
                state
                    .runs
                    .queued
                    .iter()
                    .find(|run| run.run_id == run_id)
                    .map(RunStateRef::Queued)
            })
            .or_else(|| {
                pruned
                    .filter(|run| run.run_id == run_id)
                    .map(RunStateRef::Finished)
            });
        match run {
            Some(run) => Ok(Some(self.run_state_summary(state, run).await?)),
            None => Ok(None),
        }
    }

    /// The currently executing run's summary, independent of any page window.
    pub async fn project_active_run_summary(
        &self,
        state: &CoreAgentState,
    ) -> Result<Option<RunSummaryView>, AgentApiError> {
        match state.runs.active.as_ref() {
            Some(active) => Ok(Some(
                self.run_state_summary(state, RunStateRef::Active(active))
                    .await?,
            )),
            None => Ok(None),
        }
    }

    async fn run_state_summary(
        &self,
        state: &CoreAgentState,
        run: RunStateRef<'_>,
    ) -> Result<RunSummaryView, AgentApiError> {
        let failure = match run {
            RunStateRef::Finished(run) => run.failure.as_ref(),
            RunStateRef::Active(_) | RunStateRef::Queued(_) => None,
        };
        let (id, status, accepted_at_ms, started_at_ms, finished_at_ms, usage, source) = match run {
            RunStateRef::Finished(run) => (
                run.run_id,
                core_run_status_to_api_status(run.status),
                run.accepted_at_ms,
                run.started_at_ms,
                Some(run.finished_at_ms),
                run.usage.as_ref(),
                Some(&run.source),
            ),
            RunStateRef::Active(run) => (
                run.run_id,
                core_run_status_to_api_status(run.status),
                run.accepted_at_ms,
                run.started_at_ms,
                None,
                run.usage.as_ref(),
                Some(&run.source),
            ),
            RunStateRef::Queued(run) => (
                run.run_id,
                ApiRunStatus::Queued,
                run.accepted_at_ms,
                None,
                None,
                None,
                Some(&run.source),
            ),
        };
        let pending_interactions = self.open_interactions(state, Some(id)).await?;
        Ok(RunSummaryView {
            id: api_run_id(id),
            status,
            accepted_at_ms,
            started_at_ms,
            finished_at_ms,
            source: self.project_run_summary_source(source).await?,
            usage: usage.map(llm_usage_to_api),
            pending_interactions,
            failure: match failure {
                Some(failure) => Some(
                    self.run_failure_view(failure, Some(RUN_SUMMARY_PREVIEW_BYTES))
                        .await,
                ),
                None => None,
            },
        })
    }

    async fn run_failure_view(
        &self,
        failure: &RunFailure,
        max_bytes: Option<usize>,
    ) -> api::RunFailureView {
        let message = self.run_failure_message(failure).await;
        let message_truncated = max_bytes.is_some_and(|max_bytes| message.len() > max_bytes);
        api::RunFailureView {
            kind: run_failure_kind_to_api(failure.kind.clone()),
            message: match max_bytes {
                Some(max_bytes) => truncate_utf8(&message, max_bytes),
                None => message,
            },
            message_truncated,
            entry_ids: run_failure_entry_ids(failure),
        }
    }

    async fn project_run_summary_source(
        &self,
        source: Option<&RunSource>,
    ) -> Result<RunSummarySourceView, AgentApiError> {
        match source {
            Some(RunSource::Input { input }) => {
                let first = input.first();
                let blob_ref = first.map(|entry| entry.content.content_ref.as_str().to_owned());
                let text = match first {
                    Some(entry)
                        if is_text_message_media_type(entry.content.media_type.as_deref()) =>
                    {
                        project_content_text(self.blobs, &entry.content).await?
                    }
                    Some(entry) => entry.preview.clone(),
                    None => None,
                };
                let preview_truncated = text
                    .as_ref()
                    .is_some_and(|text| text.len() > RUN_SUMMARY_PREVIEW_BYTES);
                Ok(RunSummarySourceView::Input {
                    blob_ref,
                    preview: text.map(|text| truncate_utf8(&text, RUN_SUMMARY_PREVIEW_BYTES)),
                    preview_truncated,
                })
            }
            Some(RunSource::DetachedPromise { promise_id, .. }) => {
                Ok(RunSummarySourceView::DetachedPromise {
                    promise_id: promise_id.as_str().to_owned(),
                })
            }
            None => Ok(RunSummarySourceView::Input {
                blob_ref: None,
                preview: None,
                preview_truncated: false,
            }),
        }
    }

    /// Project a sequence page using stable metadata from reducer state.
    /// Event pages never need to repeat lifecycle events or generation facts.
    pub async fn project_run_with_metadata(
        &self,
        params: ProjectRun<'_>,
    ) -> Result<RunView, AgentApiError> {
        let projection = CoreAgentProjection::new(params.entries);
        let context_entries = projection.context_entries_for_run(params.run_id);
        let projected_entries = self.project_context_entries(&context_entries).await?;

        Ok(RunView {
            id: api_run_id(params.run_id),
            status: params.status,
            output: params.output.map(content_ref_to_api),
            output_text: match params.output {
                Some(content) => project_content_text(self.blobs, content).await?,
                None => None,
            },
            started_at_ms: params.started_at_ms,
            finished_at_ms: params.finished_at_ms,
            source: match params.source {
                RunSource::DetachedPromise { promise_id, .. } => RunViewSource::DetachedPromise {
                    promise_id: promise_id.as_str().to_owned(),
                },
                RunSource::Input { input } => RunViewSource::Input {
                    items: self.project_input_entries(input).await?,
                },
            },
            entries: projected_entries,
            tool_batches: self
                .project_tool_batches_for_run(
                    &projection,
                    &context_entries,
                    params.run_id,
                    params.status,
                )
                .await?,
            usage: params.usage.map(llm_usage_to_api),
            pending_interactions: self
                .open_interactions(params.state, Some(params.run_id))
                .await?,
            failure: match params.failure {
                Some(failure) => Some(self.run_failure_view(failure, None).await),
                None => None,
            },
            earlier_events_omitted: params.earlier_events_omitted,
            model_facts: run_model_facts(params.state, params.entries, params.run_id)
                .and_then(run_model_facts_to_api),
        })
    }

    /// Open interactions of the session, or of one run, oldest first: blocking
    /// ones on the active run and non-blocking ones the session holds.
    pub async fn open_interactions(
        &self,
        state: &harness::CoreAgentState,
        run_id: Option<RunId>,
    ) -> Result<Vec<InteractionView>, AgentApiError> {
        if state.lifecycle.status != CoreAgentStatus::Open {
            return Ok(Vec::new());
        }
        let mut records = state
            .runs
            .active
            .iter()
            .flat_map(|run| run.open_interactions())
            .chain(state.interactions.values())
            .filter(|record| run_id.is_none_or(|run_id| record.request.run_id == run_id))
            .collect::<Vec<_>>();
        records.sort_by_key(|record| interaction_number(&record.request.interaction_id));
        let mut views = Vec::with_capacity(records.len());
        for record in records {
            views.push(
                self.interaction_view(&record.request, record.requested_at_ms)
                    .await?,
            );
        }
        Ok(views)
    }

    async fn interaction_view(
        &self,
        request: &harness::InteractionRequest,
        requested_at_ms: u64,
    ) -> Result<InteractionView, AgentApiError> {
        Ok(InteractionView {
            interaction_id: request.interaction_id.as_str().to_owned(),
            run_id: api_run_id(request.run_id),
            kind: interaction_kind_to_api(request.kind),
            blocking: request.is_blocking(),
            requested_at_ms,
            subject: self.interaction_subject_to_api(&request.subject).await?,
            fields: request
                .fields
                .iter()
                .map(interaction_field_to_api)
                .collect(),
        })
    }

    async fn interaction_subject_to_api(
        &self,
        subject: &harness::InteractionSubject,
    ) -> Result<InteractionSubjectView, AgentApiError> {
        match subject {
            harness::InteractionSubject::McpToolCall {
                server_id,
                server_label,
                tool_name,
                arguments_ref,
            } => {
                let arguments = self.read_blob_text(arguments_ref).await?;
                Ok(InteractionSubjectView::McpToolCall {
                    server_id: server_id.clone(),
                    server_label: server_label.clone(),
                    tool_name: tool_name.clone(),
                    arguments_ref: arguments_ref.as_str().to_owned(),
                    arguments_preview: truncate_utf8(&arguments, 4_096),
                })
            }
            harness::InteractionSubject::Question { message } => {
                Ok(InteractionSubjectView::Question {
                    message: message.clone(),
                })
            }
        }
    }

    pub async fn project_context_state(
        &self,
        revision: u64,
        entries: &[ContextEntry],
    ) -> Result<ContextView, AgentApiError> {
        Ok(ContextView {
            compaction: None,
            revision,
            entries: self
                .project_context_entries(&entries.iter().collect::<Vec<_>>())
                .await?,
        })
    }

    /// Project one entry from its authoritative content. Group projection also
    /// resolves fetch citations against earlier tool results.
    /// `superseded_by` is the newer catalog version that updated this one,
    /// known only when the caller holds the whole active context (state
    /// views); event projections pass `None`.
    pub async fn project_context_entry(
        &self,
        entry: &ContextEntry,
        superseded_by: Option<ContextEntryId>,
    ) -> Result<ContextEntryView, AgentApiError> {
        let text = match &entry.kind {
            // Binary media entries render from their preview; decoding
            // the blob as UTF-8 text would fail.
            ContextEntryKind::Message { .. } | ContextEntryKind::ReasoningState => {
                project_content_text(self.blobs, &entry.content)
                    .await?
                    .map(|full| (full, false))
            }
            ContextEntryKind::ToolCall { .. }
            | ContextEntryKind::ToolResult { .. }
            | ContextEntryKind::Catalog { .. } => {
                Some(self.bounded_blob_text(&entry.content.content_ref).await?)
            }
            _ => None,
        };
        let (text, text_truncated) = match text {
            Some((text, truncated)) => (Some(text), truncated),
            None => (None, false),
        };
        let display = match &entry.kind {
            ContextEntryKind::ProviderOpaque => self.provider_context_display(entry).await,
            _ => None,
        };
        Ok(ContextEntryView {
            id: api_item_id(entry.entry_id),
            key: entry.key.as_ref().map(|key| key.as_str().to_owned()),
            kind: context_entry_kind_to_api(&entry.kind),
            content: content_ref_to_api(&entry.content),
            origin: entry.origin.clone(),
            provenance_ref: entry
                .provenance_ref
                .as_ref()
                .map(|reference| reference.as_str().to_owned()),
            preview: entry.preview.clone(),
            provider_item_id: self.native_item_id(&entry.content).await,
            token_estimate: entry.token_estimate.as_ref().map(token_estimate_to_api),
            text,
            text_truncated,
            display,
            citations: Vec::new(),
            source: Some(context_entry_source_to_api(&entry.source)),
            supersedes: entry.supersedes.map(api_item_id),
            superseded_by: superseded_by.map(api_item_id),
        })
    }

    /// Native identity is diagnostic; missing blobs or payload IDs do not invent one.
    async fn native_item_id(&self, content: &harness::ContentRef) -> Option<String> {
        if content.media_type.as_deref() != Some("application/json")
            || !content
                .provider_kind
                .as_deref()
                .is_some_and(|kind| kind.starts_with("openai.") || kind.starts_with("anthropic."))
        {
            return None;
        }
        let bytes = self.blobs.read_bytes(&content.content_ref).await.ok()?;
        let raw: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        raw.get("id")?.as_str().map(str::to_owned)
    }

    /// Read a blob's text bounded to the inline budget, reporting whether the
    /// inline copy is a prefix of a longer body.
    async fn bounded_blob_text(
        &self,
        content_ref: &harness::BlobRef,
    ) -> Result<(String, bool), AgentApiError> {
        let full = self.read_blob_text(content_ref).await?;
        let truncated = full.len() > MAX_INLINE_TEXT_BYTES;
        Ok((truncate_utf8(&full, MAX_INLINE_TEXT_BYTES), truncated))
    }

    /// Project active context entries, resolving `supersededBy` across them.
    async fn project_context_entries(
        &self,
        entries: &[&ContextEntry],
    ) -> Result<Vec<ContextEntryView>, AgentApiError> {
        let superseded_by = superseded_by_map(entries);
        self.project_context_entry_group(entries, &superseded_by)
            .await
    }

    async fn project_context_event_entries(
        &self,
        entries: &[ContextEntry],
    ) -> Result<Vec<ContextEntryView>, AgentApiError> {
        self.project_context_entry_group(&entries.iter().collect::<Vec<_>>(), &BTreeMap::new())
            .await
    }

    async fn project_context_entry_group(
        &self,
        entries: &[&ContextEntry],
        superseded_by: &BTreeMap<ContextEntryId, ContextEntryId>,
    ) -> Result<Vec<ContextEntryView>, AgentApiError> {
        let mut views = try_join_all(entries.iter().map(|entry| {
            self.project_context_entry(entry, superseded_by.get(&entry.entry_id).copied())
        }))
        .await?;
        self.attach_citations(entries, &mut views).await;
        Ok(views)
    }

    /// Project citations from each assistant message's own native payload.
    /// Fetch citations may refer to earlier tool results in the same turn.
    async fn attach_citations(&self, entries: &[&ContextEntry], views: &mut [ContextEntryView]) {
        for (index, entry) in entries.iter().enumerate() {
            if !matches!(
                entry.kind,
                ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant
                }
            ) {
                continue;
            }
            let citations = match entry.content.provider_kind.as_deref() {
                Some(ANTHROPIC_MESSAGES_TEXT_BLOCKS_PROVIDER_KIND) => {
                    let Some(blocks) = self.read_context_json(entry).await else {
                        continue;
                    };
                    let fetched_urls = if anthropic_has_document_citations(&blocks) {
                        self.fetched_urls_before(entries, index).await
                    } else {
                        Vec::new()
                    };
                    anthropic_citations(&blocks, &fetched_urls)
                }
                Some(
                    OPENAI_RESPONSES_MESSAGE_PROVIDER_KIND
                    | llm_clients::content::OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND,
                ) => {
                    let Some(item) = self.read_context_json(entry).await else {
                        continue;
                    };
                    openai_citations(&item)
                }
                _ => continue,
            };
            views[index].citations = citations;
        }
    }

    /// URLs of the fetch results earlier in the same turn, in response order.
    /// Anthropic fetch citations locate a document by that index instead of
    /// naming its URL.
    async fn fetched_urls_before(&self, entries: &[&ContextEntry], index: usize) -> Vec<String> {
        let source = &entries[index].source;
        let mut urls = Vec::new();
        for entry in entries[..index].iter().filter(|entry| {
            entry.source == *source
                && entry.content.provider_kind.as_deref()
                    == Some(ANTHROPIC_MESSAGES_SERVER_TOOL_RESULT_PROVIDER_KIND)
        }) {
            let Some(block) = self.read_context_json(entry).await else {
                continue;
            };
            if block.get("type").and_then(Value::as_str) != Some("web_fetch_tool_result") {
                continue;
            }
            if let Some(url) = block
                .get("content")
                .and_then(|content| content.get("url"))
                .and_then(Value::as_str)
            {
                urls.push(url.to_owned());
            }
        }
        urls
    }

    async fn read_context_json(&self, entry: &ContextEntry) -> Option<Value> {
        let text = self.read_blob_text(&entry.content.content_ref).await.ok()?;
        serde_json::from_str(&text).ok()
    }

    pub async fn project_input_entries(
        &self,
        input: &[ContextEntryInput],
    ) -> Result<Vec<InputItem>, AgentApiError> {
        try_join_all(input.iter().map(|entry| async move {
            Ok(match entry.kind {
                ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                } => {
                    // Binary media entries project as media items; decoding
                    // the blob as UTF-8 text would fail.
                    if is_text_message_media_type(entry.content.media_type.as_deref()) {
                        InputItem::Text {
                            provenance_ref: entry.provenance_ref.as_ref().map(ToString::to_string),
                            origin: entry.origin.clone(),
                            text: project_content_text(self.blobs, &entry.content)
                                .await?
                                .unwrap_or_default(),
                        }
                    } else {
                        let mime = entry.content.media_type.clone().unwrap_or_default();
                        InputItem::Media {
                            origin: entry.origin.clone(),
                            blob_ref: entry.content.content_ref.as_str().to_owned(),
                            kind: media_kind_for_mime(&mime),
                            mime,
                            name: harness::media::media_preview_name(entry.preview.as_deref()),
                        }
                    }
                }
                _ => InputItem::TextRef {
                    provenance_ref: entry.provenance_ref.as_ref().map(ToString::to_string),
                    origin: entry.origin.clone(),
                    blob_ref: entry.content.content_ref.as_str().to_owned(),
                },
            })
        }))
        .await
    }

    pub async fn project_entry(
        &self,
        session_id: &SessionId,
        entry: &CoreAgentEntry,
    ) -> Result<SessionEventView, AgentApiError> {
        let mut joins = event_joins_to_api(&entry.joins);
        // Steering carries its submission identity in the durable event. Expose
        // it through the same public join used to reconcile ordinary run input.
        if let CoreAgentEvent::Run(RunEvent::SteeringAccepted { submission_id, .. }) = &entry.event
        {
            joins.submission_id = Some(submission_id.as_str().to_owned());
        }
        Ok(SessionEventView {
            cursor: event_cursor(entry.position.seq),
            session_id: session_id.as_str().to_owned(),
            observed_at_ms: entry.observed_at_ms,
            joins,
            kind: self
                .project_event_kind_at(&entry.event, entry.observed_at_ms)
                .await?,
        })
    }

    #[cfg(test)]
    async fn project_event_kind(
        &self,
        kind: &CoreAgentEvent,
    ) -> Result<SessionEventKindView, AgentApiError> {
        self.project_event_kind_at(kind, 0).await
    }

    /// `observed_at_ms` is when the event was appended.
    pub async fn project_event_kind_at(
        &self,
        kind: &CoreAgentEvent,
        observed_at_ms: u64,
    ) -> Result<SessionEventKindView, AgentApiError> {
        match kind {
            CoreAgentEvent::CodeTool(event) => {
                use api::CodeToolProgressPhase as Phase;
                let (execution_id, request_id, phase, status) = match event {
                    harness::CodeToolEvent::ScopeOpened { scope } => {
                        (scope.execution_id.clone(), None, Phase::ScopeOpened, None)
                    }
                    harness::CodeToolEvent::CallAdmitted { call, .. } => (
                        call.origin.execution_id.clone(),
                        Some(call.origin.request_id.clone()),
                        Phase::CallAdmitted,
                        None,
                    ),
                    harness::CodeToolEvent::CallDeferred { origin, .. } => (
                        origin.execution_id.clone(),
                        Some(origin.request_id.clone()),
                        Phase::CallDeferred,
                        None,
                    ),
                    harness::CodeToolEvent::CallCompleted { origin, result } => (
                        origin.execution_id.clone(),
                        Some(origin.request_id.clone()),
                        Phase::CallCompleted,
                        Some(core_tool_status_to_api_status(result.status)),
                    ),
                    harness::CodeToolEvent::ScopeClosed { execution_id, .. } => {
                        (execution_id.clone(), None, Phase::ScopeClosed, None)
                    }
                };
                Ok(SessionEventKindView::CodeToolProgress {
                    execution_id,
                    request_id,
                    phase,
                    status,
                })
            }
            CoreAgentEvent::Lifecycle(event) => match event {
                CoreAgentLifecycleEvent::Opened { config, .. } => {
                    Ok(SessionEventKindView::SessionOpened {
                        model: Some(model_to_api(&config.model)),
                    })
                }
                CoreAgentLifecycleEvent::ConfigChanged {
                    config,
                    revision,
                    origin,
                } => Ok(SessionEventKindView::SessionConfigChanged {
                    model: Some(model_to_api(&config.model)),
                    revision: *revision,
                    environment_id: config
                        .environment
                        .as_ref()
                        .map(|environment| environment.environment_id.clone()),
                    origin: Some(config_origin_to_api(origin)),
                }),
                CoreAgentLifecycleEvent::ConfigRefused { origin, message } => {
                    Ok(SessionEventKindView::SessionConfigRefused {
                        origin: config_origin_to_api(origin),
                        message: message.clone(),
                    })
                }
                CoreAgentLifecycleEvent::Closed => Ok(SessionEventKindView::SessionClosed),
            },
            CoreAgentEvent::WorkflowToolConfig(event) => match event {
                harness::WorkflowToolConfigEvent::DeclaredBindingsAdmitted {
                    lifecycle_controller,
                    creation_fingerprint,
                    bindings,
                    ..
                } => Ok(SessionEventKindView::WorkflowToolsConfigured {
                    lifecycle_controller_workflow_kind: lifecycle_controller
                        .as_ref()
                        .map(|controller| controller.workflow_kind.clone()),
                    creation_fingerprint: creation_fingerprint.clone(),
                    workflow_tool_ids: bindings
                        .iter()
                        .map(|binding| binding.definition.workflow_tool_id.as_str().to_owned())
                        .collect(),
                }),
                harness::WorkflowToolConfigEvent::SystemBindingAdmitted { binding } => {
                    Ok(SessionEventKindView::SystemWorkflowToolConfigured {
                        workflow_tool_id: binding.definition.workflow_tool_id.as_str().to_owned(),
                        binding_fingerprint: binding.binding_fingerprint.clone(),
                    })
                }
            },
            CoreAgentEvent::WorkflowTool(event) => match event {
                harness::WorkflowToolEvent::Invoked { invocation } => {
                    Ok(SessionEventKindView::WorkflowToolInvoked {
                        invocation_id: invocation.invocation_id.as_str().to_owned(),
                        workflow_tool_id: invocation.workflow_tool_id.as_str().to_owned(),
                        semantic_type: invocation.semantic_type.clone(),
                        schema_revision: invocation.schema_revision,
                        binding_fingerprint: invocation.binding_fingerprint.clone(),
                        run_id: api_run_id(invocation.run_id),
                        turn_id: api_turn_id(invocation.turn_id),
                        batch_id: api_tool_batch_id(invocation.tool_batch_id),
                        call_id: invocation.tool_call_id.as_str().to_owned(),
                        arguments_ref: invocation.arguments_ref.as_str().to_owned(),
                        completion_promises: invocation.completion_promises.as_ref().map(
                            |promises| {
                                promises
                                    .iter()
                                    .map(|(key, promise_id)| {
                                        (key.clone(), promise_id.as_str().to_owned())
                                    })
                                    .collect()
                            },
                        ),
                    })
                }
                harness::WorkflowToolEvent::StartRequested {
                    invocation,
                    execution_id,
                } => Ok(SessionEventKindView::WorkflowToolStartRequested {
                    invocation_id: invocation.invocation_id.as_str().to_owned(),
                    workflow_tool_id: invocation.workflow_tool_id.as_str().to_owned(),
                    semantic_type: invocation.semantic_type.clone(),
                    schema_revision: invocation.schema_revision,
                    binding_fingerprint: invocation.binding_fingerprint.clone(),
                    run_id: api_run_id(invocation.run_id),
                    turn_id: api_turn_id(invocation.turn_id),
                    batch_id: api_tool_batch_id(invocation.tool_batch_id),
                    call_id: invocation.tool_call_id.as_str().to_owned(),
                    arguments_ref: invocation.arguments_ref.as_str().to_owned(),
                    execution_id: execution_id.clone(),
                    completion_promises: invocation
                        .completion_promises
                        .as_ref()
                        .map(|promises| {
                            promises
                                .iter()
                                .map(|(key, promise_id)| {
                                    (key.clone(), promise_id.as_str().to_owned())
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                }),
                harness::WorkflowToolEvent::StartFailed {
                    invocation_id,
                    error_ref,
                } => Ok(SessionEventKindView::WorkflowToolStartFailed {
                    invocation_id: invocation_id.as_str().to_owned(),
                    error_ref: error_ref.as_str().to_owned(),
                }),
                harness::WorkflowToolEvent::DeliveryFailed {
                    invocation_id,
                    error_ref,
                } => Ok(SessionEventKindView::WorkflowToolDeliveryFailed {
                    invocation_id: invocation_id.as_str().to_owned(),
                    error_ref: error_ref.as_str().to_owned(),
                }),
            },
            CoreAgentEvent::Run(event) => match event {
                RunEvent::Accepted(accepted) => Ok(SessionEventKindView::RunAccepted {
                    run_id: api_run_id(accepted.run_id),
                    submission_id: accepted
                        .submission_id
                        .as_ref()
                        .map(|id| id.as_str().to_owned()),
                    source: match &accepted.source {
                        RunSource::DetachedPromise { promise_id, .. } => {
                            RunAcceptedSourceView::DetachedPromise {
                                promise_id: promise_id.as_str().to_owned(),
                            }
                        }
                        RunSource::Input { input } => RunAcceptedSourceView::Input {
                            entries: project_context_entry_inputs(input),
                        },
                    },
                    requested_by: attribution(accepted.requested_by.as_ref()),
                }),
                RunEvent::Started { run_id } => Ok(SessionEventKindView::RunStarted {
                    run_id: api_run_id(*run_id),
                }),
                RunEvent::Prepared { run_id, input, .. } => Ok(SessionEventKindView::RunPrepared {
                    run_id: api_run_id(*run_id),
                    input: project_context_entry_inputs(input),
                }),
                RunEvent::SteeringAccepted {
                    run_id,
                    steering_id,
                    input,
                    requested_by,
                    ..
                } => Ok(SessionEventKindView::RunSteeringAccepted {
                    run_id: api_run_id(*run_id),
                    steering_id: api_steering_id(*steering_id),
                    input: project_context_entry_inputs(input),
                    requested_by: attribution(requested_by.as_ref()),
                }),
                RunEvent::CancellationRequested {
                    run_id,
                    requested_by,
                } => Ok(SessionEventKindView::RunCancellationRequested {
                    run_id: api_run_id(*run_id),
                    requested_by: attribution(requested_by.as_ref()),
                }),
                RunEvent::RunningCommandsRaised {
                    run_id,
                    promise_ids,
                } => Ok(SessionEventKindView::RunRunningCommandsRaised {
                    run_id: api_run_id(*run_id),
                    promise_ids: promise_ids
                        .iter()
                        .map(|promise_id| promise_id.as_str().to_owned())
                        .collect(),
                }),
                RunEvent::Completed { run_id, output } => Ok(SessionEventKindView::RunCompleted {
                    run_id: api_run_id(*run_id),
                    output: output.as_ref().map(content_ref_to_api),
                }),
                RunEvent::Failed { run_id, failure } => Ok(SessionEventKindView::RunFailed {
                    run_id: api_run_id(*run_id),
                    kind: run_failure_kind_to_api(failure.kind.clone()),
                    message: self.run_failure_message(failure).await,
                    entry_ids: run_failure_entry_ids(failure),
                }),
                RunEvent::Cancelled { run_id } | RunEvent::ForceCancelled { run_id } => {
                    Ok(SessionEventKindView::RunCancelled {
                        run_id: api_run_id(*run_id),
                        requested_by: None,
                    })
                }
                RunEvent::QueuedCancelled {
                    run_id,
                    requested_by,
                } => Ok(SessionEventKindView::RunCancelled {
                    run_id: api_run_id(*run_id),
                    requested_by: attribution(requested_by.as_ref()),
                }),
            },
            CoreAgentEvent::Interaction(event) => match event {
                harness::InteractionEvent::Requested { interaction } => {
                    Ok(SessionEventKindView::InteractionRequested {
                        run_id: api_run_id(interaction.run_id),
                        interaction: self.interaction_view(interaction, observed_at_ms).await?,
                    })
                }
                harness::InteractionEvent::RunParked { run_id } => {
                    Ok(SessionEventKindView::InteractionRunParked {
                        run_id: api_run_id(*run_id),
                    })
                }
                harness::InteractionEvent::RunUnparked { run_id } => {
                    Ok(SessionEventKindView::InteractionRunUnparked {
                        run_id: api_run_id(*run_id),
                    })
                }
                harness::InteractionEvent::Responded {
                    interaction_id,
                    run_id,
                    action,
                    values,
                    note,
                    responded_by,
                } => Ok(SessionEventKindView::InteractionResponded {
                    run_id: api_run_id(*run_id),
                    interaction_id: interaction_id.as_str().to_owned(),
                    action: interaction_action_to_api(*action),
                    values: interaction_values_to_api(values),
                    note: note.clone(),
                    responded_by: attribution(responded_by.as_ref()),
                }),
                harness::InteractionEvent::Expired {
                    interaction_id,
                    run_id,
                } => Ok(SessionEventKindView::InteractionExpired {
                    run_id: api_run_id(*run_id),
                    interaction_id: interaction_id.as_str().to_owned(),
                }),
            },
            CoreAgentEvent::Promise(event) => match event {
                harness::PromiseEvent::Created { promise } => {
                    Ok(SessionEventKindView::PromiseCreated {
                        promise_id: promise.promise_id.as_str().to_owned(),
                        source: promise_source_to_api(&promise.source),
                        command: match &promise.source {
                            harness::PromiseSource::Process { command, .. } => {
                                Some(command.clone())
                            }
                            harness::PromiseSource::Timer { .. }
                            | harness::PromiseSource::Workflow { .. } => None,
                        },
                    })
                }
                harness::PromiseEvent::Resolved {
                    promise_id,
                    payload_ref,
                    summary,
                } => Ok(SessionEventKindView::PromiseResolved {
                    promise_id: promise_id.as_str().to_owned(),
                    payload_ref: payload_ref.as_ref().map(|ref_| ref_.as_str().to_owned()),
                    summary: summary.clone(),
                }),
                harness::PromiseEvent::Failed {
                    promise_id,
                    error_ref,
                    summary,
                } => Ok(SessionEventKindView::PromiseFailed {
                    promise_id: promise_id.as_str().to_owned(),
                    error_ref: error_ref.as_ref().map(|ref_| ref_.as_str().to_owned()),
                    summary: summary.clone(),
                }),
                harness::PromiseEvent::Cancelled { promise_id } => {
                    Ok(SessionEventKindView::PromiseCancelled {
                        promise_id: promise_id.as_str().to_owned(),
                    })
                }
                harness::PromiseEvent::Detached { promise_id, notify } => {
                    Ok(SessionEventKindView::PromiseDetached {
                        promise_id: promise_id.as_str().to_owned(),
                        notify: *notify,
                    })
                }
                harness::PromiseEvent::Delivered { promise_ids } => {
                    Ok(SessionEventKindView::PromiseDelivered {
                        promise_ids: promise_ids
                            .iter()
                            .map(|promise_id| promise_id.as_str().to_owned())
                            .collect(),
                    })
                }
            },
            CoreAgentEvent::Turn(event) => match event {
                TurnEvent::Started { turn_id, run_id } => Ok(SessionEventKindView::TurnStarted {
                    run_id: api_run_id(*run_id),
                    turn_id: api_turn_id(*turn_id),
                }),
                TurnEvent::Planned {
                    turn_id, run_id, ..
                } => Ok(SessionEventKindView::TurnPlanned {
                    run_id: api_run_id(*run_id),
                    turn_id: api_turn_id(*turn_id),
                }),
                TurnEvent::GenerationRequested { turn_id, run_id } => {
                    Ok(SessionEventKindView::TurnGenerationRequested {
                        run_id: api_run_id(*run_id),
                        turn_id: api_turn_id(*turn_id),
                    })
                }
                TurnEvent::GenerationCompleted {
                    turn_id,
                    run_id,
                    status,
                    facts,
                } => Ok(SessionEventKindView::TurnGenerationCompleted {
                    run_id: api_run_id(*run_id),
                    turn_id: api_turn_id(*turn_id),
                    status: llm_generation_status_to_api(status),
                    usage: facts.usage.as_ref().map(llm_usage_to_api),
                }),
                TurnEvent::Completed { turn_id, .. } => Ok(SessionEventKindView::TurnCompleted {
                    turn_id: api_turn_id(*turn_id),
                }),
                TurnEvent::Cancelled { turn_id, run_id } => {
                    Ok(SessionEventKindView::TurnCancelled {
                        run_id: api_run_id(*run_id),
                        turn_id: api_turn_id(*turn_id),
                    })
                }
            },
            CoreAgentEvent::Context(event) => match event {
                ContextEvent::EntriesApplied {
                    base_revision,
                    entries,
                    ..
                } => {
                    let projected = self.project_context_event_entries(entries).await?;
                    Ok(SessionEventKindView::ContextEntriesApplied {
                        base_revision: *base_revision,
                        revision: context_event_revision(*base_revision)?,
                        entries: projected,
                    })
                }
                ContextEvent::EntriesRemoved {
                    base_revision,
                    entry_ids,
                    reason,
                } => Ok(SessionEventKindView::ContextEntriesRemoved {
                    base_revision: *base_revision,
                    revision: context_event_revision(*base_revision)?,
                    entry_ids: entry_ids
                        .iter()
                        .map(|entry_id| api_item_id(*entry_id))
                        .collect(),
                    reason: context_removal_reason_to_api(reason),
                }),
                ContextEvent::EntriesReplaced {
                    base_revision,
                    entries,
                } => {
                    let projected = self.project_context_event_entries(entries).await?;
                    Ok(SessionEventKindView::ContextEntriesReplaced {
                        base_revision: *base_revision,
                        revision: context_event_revision(*base_revision)?,
                        entries: projected,
                    })
                }
                ContextEvent::KeysRemoved {
                    base_revision,
                    keys,
                } => Ok(SessionEventKindView::ContextKeysRemoved {
                    base_revision: *base_revision,
                    revision: context_event_revision(*base_revision)?,
                    keys: keys.iter().map(|key| key.as_str().to_owned()).collect(),
                }),
                ContextEvent::KeyPrefixReplaced {
                    base_revision,
                    key_prefix,
                    entries,
                } => {
                    let projected = self.project_context_event_entries(entries).await?;
                    Ok(SessionEventKindView::ContextKeyPrefixReplaced {
                        base_revision: *base_revision,
                        revision: context_event_revision(*base_revision)?,
                        key_prefix: key_prefix.as_str().to_owned(),
                        entries: projected,
                    })
                }
                ContextEvent::CompactionRequested {
                    base_revision,
                    trigger,
                    ..
                } => Ok(SessionEventKindView::ContextCompactionRequested {
                    base_revision: *base_revision,
                    revision: context_event_revision(*base_revision)?,
                    trigger: context_compaction_trigger_to_api(*trigger),
                }),
                ContextEvent::CompactionQueued { base_revision } => {
                    Ok(SessionEventKindView::ContextCompactionQueued {
                        base_revision: *base_revision,
                    })
                }
                ContextEvent::CompactionFinished {
                    usage,
                    calls,
                    base_revision,
                    status,
                    failure_ref,
                } => Ok(SessionEventKindView::ContextCompactionFinished {
                    usage: usage.as_ref().map(llm_usage_to_api),
                    calls: *calls,
                    base_revision: *base_revision,
                    revision: context_event_revision(*base_revision)?,
                    status: context_compaction_status_to_api(*status),
                    failure_ref: failure_ref
                        .as_ref()
                        .map(|blob_ref| blob_ref.as_str().to_owned()),
                }),
            },
            // Only old logs have these. They said which machine the session worked on.
            CoreAgentEvent::Environment(event) => Ok(SessionEventKindView::SessionConfigChanged {
                model: None,
                revision: 0,
                environment_id: match event {
                    harness::EnvironmentEvent::ActiveEnvironmentSet { environment_id } => {
                        Some(environment_id.as_str().to_owned())
                    }
                    harness::EnvironmentEvent::ActiveEnvironmentCleared => None,
                },
                origin: None,
            }),
            CoreAgentEvent::ToolConfig(event) => match event {
                ToolConfigEvent::ToolsReplaced { base_revision, .. } => {
                    Ok(SessionEventKindView::ToolsReplaced {
                        base_revision: *base_revision,
                        revision: tool_event_revision(*base_revision)?,
                    })
                }
                ToolConfigEvent::ToolsPatched {
                    base_revision,
                    patch,
                } => Ok(SessionEventKindView::ToolsPatched {
                    base_revision: *base_revision,
                    revision: tool_event_revision(*base_revision)?,
                    upserted: patch
                        .upsert
                        .iter()
                        .map(|tool| tool.id.as_str().to_owned())
                        .collect(),
                    removed: patch
                        .remove
                        .iter()
                        .map(|tool_name| tool_name.as_str().to_owned())
                        .collect(),
                }),
            },
            CoreAgentEvent::Tool(event) => match event {
                ToolEvent::BatchStarted {
                    run_id,
                    turn_id,
                    batch_id,
                    calls,
                    ..
                } => Ok(SessionEventKindView::ToolBatchStarted {
                    run_id: api_run_id(*run_id),
                    turn_id: api_turn_id(*turn_id),
                    batch_id: api_tool_batch_id(*batch_id),
                    calls: self.project_tool_call_events(calls).await?,
                }),
                ToolEvent::CallStarted {
                    run_id,
                    turn_id,
                    batch_id,
                    call_id,
                    ..
                } => Ok(SessionEventKindView::ToolCallStarted {
                    run_id: api_run_id(*run_id),
                    turn_id: api_turn_id(*turn_id),
                    batch_id: api_tool_batch_id(*batch_id),
                    call_id: call_id.as_str().to_owned(),
                }),
                ToolEvent::CallCompleted {
                    run_id,
                    turn_id,
                    batch_id,
                    result,
                } => Ok(SessionEventKindView::ToolCallCompleted {
                    run_id: api_run_id(*run_id),
                    turn_id: api_turn_id(*turn_id),
                    batch_id: api_tool_batch_id(*batch_id),
                    call_id: result.call_id.as_str().to_owned(),
                    status: core_tool_status_to_api_status(result.status),
                    effects: tool_effects_to_api(&result.effects),
                    output_bytes: result.output_bytes,
                    truncated: result.truncated,
                }),
                ToolEvent::BatchParked {
                    run_id,
                    turn_id,
                    batch_id,
                    ..
                } => Ok(SessionEventKindView::ToolBatchParked {
                    run_id: api_run_id(*run_id),
                    turn_id: api_turn_id(*turn_id),
                    batch_id: api_tool_batch_id(*batch_id),
                }),
                ToolEvent::BatchUnparked {
                    run_id,
                    turn_id,
                    batch_id,
                } => Ok(SessionEventKindView::ToolBatchUnparked {
                    run_id: api_run_id(*run_id),
                    turn_id: api_turn_id(*turn_id),
                    batch_id: api_tool_batch_id(*batch_id),
                }),
                ToolEvent::BatchCompleted {
                    run_id,
                    turn_id,
                    batch_id,
                } => Ok(SessionEventKindView::ToolBatchCompleted {
                    run_id: api_run_id(*run_id),
                    turn_id: api_turn_id(*turn_id),
                    batch_id: api_tool_batch_id(*batch_id),
                }),
            },
        }
    }

    async fn project_tool_call_events(
        &self,
        calls: &[ObservedToolCall],
    ) -> Result<Vec<ToolCallEventView>, AgentApiError> {
        try_join_all(calls.iter().map(|call| async move {
            let arguments = self.read_blob_text(&call.arguments_ref).await?;
            Ok(ToolCallEventView {
                tool_id: call.tool_id().map(|id| id.as_str().to_owned()),
                call_id: call.call_id.as_str().to_owned(),
                tool_name: call.tool_name.as_str().to_owned(),
                arguments_ref: call.arguments_ref.as_str().to_owned(),
                arguments: Some(truncate_utf8(&arguments, MAX_INLINE_TEXT_BYTES)),
                display: tool_call_display(
                    call.target.as_ref(),
                    call.tool_name.as_str(),
                    &arguments,
                ),
            })
        }))
        .await
    }

    async fn project_tool_batches_for_run(
        &self,
        projection: &CoreAgentProjection<'_>,
        context_entries: &[&ContextEntry],
        run_id: RunId,
        run_status: ApiRunStatus,
    ) -> Result<Vec<ToolBatchView>, AgentApiError> {
        let result_by_call = self.project_tool_results_for_run(context_entries).await?;
        let effect_by_call = tool_effects_for_run(projection, run_id);
        let mut batches = Vec::new();
        let mut completed_batches = BTreeMap::new();

        for entry in projection.entries() {
            let CoreAgentEvent::Tool(event) = &entry.event else {
                continue;
            };
            match event {
                ToolEvent::BatchStarted {
                    run_id: event_run_id,
                    turn_id,
                    batch_id,
                    calls,
                    ..
                } if *event_run_id == run_id => {
                    let projected_calls = try_join_all(calls.iter().map(|call| async {
                        let result = result_by_call.get(call.call_id.as_str());
                        let arguments = self.read_blob_text(&call.arguments_ref).await?;
                        Ok(ToolCallView {
                            tool_id: call.tool_id().map(|id| id.as_str().to_owned()),
                            call_id: call.call_id.as_str().to_owned(),
                            tool_name: call.tool_name.as_str().to_owned(),
                            arguments_ref: call.arguments_ref.as_str().to_owned(),
                            arguments: Some(truncate_utf8(&arguments, MAX_INLINE_TEXT_BYTES)),
                            arguments_preview_truncated: arguments.len() > MAX_INLINE_TEXT_BYTES,
                            output: result.and_then(|result| result.output.clone()),
                            output_ref: result.map(|result| result.output_ref.clone()),
                            output_preview_truncated: result
                                .is_some_and(|result| result.output_preview_truncated),
                            output_bytes: None,
                            truncated: false,
                            is_error: result.is_some_and(|result| result.is_error),
                            // A call that names no tool never starts. Any other is
                            // only requested until its start commits.
                            status: result.map(|result| result.status).unwrap_or(
                                if call.target.is_some() {
                                    ToolItemStatus::Requested
                                } else {
                                    ToolItemStatus::Unavailable
                                },
                            ),
                            effects: effect_by_call
                                .get(call.call_id.as_str())
                                .cloned()
                                .unwrap_or_default(),
                            display: tool_call_display(
                                call.target.as_ref(),
                                call.tool_name.as_str(),
                                &arguments,
                            ),
                            started_at_ms: None,
                            finished_at_ms: None,
                            duration_ms: None,
                            media: result
                                .map(|result| result.media.clone())
                                .unwrap_or_default(),
                        })
                    }))
                    .await?;
                    batches.push(ToolBatchView {
                        id: api_tool_batch_id(*batch_id),
                        turn_id: api_turn_id(*turn_id),
                        status: ToolItemStatus::Running,
                        calls: projected_calls,
                    });
                }
                ToolEvent::CallStarted {
                    run_id: event_run_id,
                    batch_id,
                    call_id,
                    ..
                } if *event_run_id == run_id => {
                    let batch_id = api_tool_batch_id(*batch_id);
                    if let Some(call) = batches
                        .iter_mut()
                        .find(|batch| batch.id == batch_id)
                        .and_then(|batch| {
                            batch
                                .calls
                                .iter_mut()
                                .find(|call| call.call_id == call_id.as_str())
                        })
                    {
                        call.started_at_ms = Some(entry.observed_at_ms);
                        if call.status == ToolItemStatus::Requested {
                            call.status = ToolItemStatus::Running;
                        }
                    }
                }
                // The durable per-call completion carries the harness's call
                // status; it distinguishes `cancelled` from `failed`, which
                // the model-visible result entry alone cannot.
                ToolEvent::CallCompleted {
                    run_id: event_run_id,
                    batch_id,
                    result,
                    ..
                } if *event_run_id == run_id => {
                    let batch_id = api_tool_batch_id(*batch_id);
                    if let Some(call) = batches
                        .iter_mut()
                        .find(|batch| batch.id == batch_id)
                        .and_then(|batch| {
                            batch
                                .calls
                                .iter_mut()
                                .find(|call| call.call_id == result.call_id.as_str())
                        })
                    {
                        call.status = core_tool_status_to_api_status(result.status);
                        call.is_error = result.status.is_error();
                        call.finished_at_ms = Some(entry.observed_at_ms);
                        call.duration_ms = result.duration_ms;
                        call.output_bytes = result.output_bytes;
                        call.truncated = result.truncated;
                    }
                }
                ToolEvent::BatchCompleted {
                    run_id: event_run_id,
                    batch_id,
                    ..
                } if *event_run_id == run_id => {
                    completed_batches.insert(api_tool_batch_id(*batch_id), true);
                }
                _ => {}
            }
        }

        for batch in &mut batches {
            if completed_batches.contains_key(&batch.id) {
                for call in &mut batch.calls {
                    if matches!(
                        call.status,
                        ToolItemStatus::Running | ToolItemStatus::Requested
                    ) {
                        call.status = ToolItemStatus::Unavailable;
                    }
                }
            } else if matches!(
                run_status,
                ApiRunStatus::Completed | ApiRunStatus::Failed | ApiRunStatus::Cancelled
            ) {
                // The run ended with this batch open, so a call with no completion
                // of its own never finished, whatever result answers it in context.
                for call in &mut batch.calls {
                    if call.finished_at_ms.is_none() {
                        call.status = ToolItemStatus::Cancelled;
                        call.is_error = true;
                    }
                }
            }
            batch.status = aggregate_api_tool_status(&batch.calls);
        }

        Ok(batches)
    }

    /// Tool results keyed by call, each with the media entries the tool
    /// appended after it: the user-role media messages that follow a tool
    /// result entry, in order, until the next non-media entry.
    async fn project_tool_results_for_run(
        &self,
        context_entries: &[&ContextEntry],
    ) -> Result<BTreeMap<String, ProjectedToolResult>, AgentApiError> {
        let mut media_by_call: BTreeMap<String, Vec<ToolCallMediaView>> = BTreeMap::new();
        let mut current_call: Option<String> = None;
        for item in context_entries {
            match &item.kind {
                ContextEntryKind::ToolResult { call_id, .. } => {
                    current_call = Some(call_id.as_str().to_owned());
                }
                ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                } if matches!(item.source, ContextEntrySource::Tool { .. })
                    && harness::media::is_media_content(&item.content) =>
                {
                    if let Some(call_id) = &current_call {
                        media_by_call
                            .entry(call_id.clone())
                            .or_default()
                            .push(tool_call_media_view(item));
                    }
                }
                _ => current_call = None,
            }
        }
        let projected = try_join_all(context_entries.iter().filter_map(|item| {
            let ContextEntryKind::ToolResult { call_id, is_error } = &item.kind else {
                return None;
            };
            let media = media_by_call.remove(call_id.as_str()).unwrap_or_default();
            Some(async move {
                let output = self.read_blob_text(&item.content.content_ref).await?;
                Ok((
                    call_id.as_str().to_owned(),
                    ProjectedToolResult {
                        output: Some(truncate_utf8(&output, MAX_INLINE_TEXT_BYTES)),
                        output_ref: item.content.content_ref.as_str().to_owned(),
                        output_preview_truncated: output.len() > MAX_INLINE_TEXT_BYTES,
                        is_error: *is_error,
                        status: if *is_error {
                            ToolItemStatus::Failed
                        } else {
                            ToolItemStatus::Succeeded
                        },
                        media,
                    },
                ))
            })
        }))
        .await?;
        Ok(projected.into_iter().collect())
    }

    async fn provider_context_display(
        &self,
        item: &ContextEntry,
    ) -> Option<ProviderContextDisplayView> {
        let display: fn(&Value) -> Option<ProviderContextDisplayView> =
            match item.content.provider_kind.as_deref() {
                Some(OPENAI_RESPONSES_MCP_CALL_PROVIDER_KIND) => openai_mcp_call_display,
                Some(OPENAI_RESPONSES_WEB_SEARCH_CALL_PROVIDER_KIND) => {
                    openai_web_search_call_display
                }
                Some(ANTHROPIC_MESSAGES_SERVER_TOOL_USE_PROVIDER_KIND) => {
                    anthropic_server_tool_use_display
                }
                _ => return None,
            };
        let text = self.read_blob_text(&item.content.content_ref).await.ok()?;
        let value = serde_json::from_str::<Value>(&text).ok()?;
        display(&value)
    }

    async fn read_blob_text(&self, blob_ref: &harness::BlobRef) -> Result<String, AgentApiError> {
        self.blobs
            .read_text(blob_ref)
            .await
            .map_err(map_blob_store_error)
    }

    async fn run_failure_message(&self, failure: &RunFailure) -> String {
        if let Some(message_ref) = &failure.message_ref
            && let Ok(message) = self.read_blob_text(message_ref).await
        {
            return message;
        }
        UNREADABLE_RUN_FAILURE_MESSAGE.to_owned()
    }
}

fn citation_view(
    url: &str,
    title: Option<&str>,
    cited_text: Option<&str>,
) -> Option<api::CitationView> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return None;
    }
    Some(api::CitationView {
        url: url.to_owned(),
        title: title.map(ToOwned::to_owned),
        cited_text: cited_text.map(ToOwned::to_owned),
    })
}

fn anthropic_block_citations(blocks: &Value) -> impl Iterator<Item = &Value> {
    blocks.as_array().into_iter().flatten().flat_map(|block| {
        block
            .get("citations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    })
}

fn anthropic_has_document_citations(blocks: &Value) -> bool {
    anthropic_block_citations(blocks)
        .any(|citation| citation.get("url").and_then(Value::as_str).is_none())
}

/// The sources cited across one message's text blocks, in block order and
/// unique by URL. Search citations name their URL; fetch citations locate a
/// document index among the turn's fetch results.
fn anthropic_citations(blocks: &Value, fetched_urls: &[String]) -> Vec<api::CitationView> {
    let mut seen = BTreeSet::new();
    anthropic_block_citations(blocks)
        .filter_map(|citation| {
            let url = match citation.get("url").and_then(Value::as_str) {
                Some(url) => url,
                None => anthropic_fetched_citation_url(citation, fetched_urls)?,
            };
            if !seen.insert(url.to_owned()) {
                return None;
            }
            citation_view(
                url,
                citation
                    .get("title")
                    .or_else(|| citation.get("document_title"))
                    .and_then(Value::as_str),
                citation.get("cited_text").and_then(Value::as_str),
            )
        })
        .collect()
}

fn anthropic_fetched_citation_url<'a>(
    citation: &Value,
    fetched_urls: &'a [String],
) -> Option<&'a str> {
    if !matches!(
        citation.get("type").and_then(Value::as_str),
        Some("char_location" | "page_location" | "content_block_location")
    ) {
        return None;
    }
    let document_index = citation
        .get("document_index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok());
    match document_index {
        Some(index) => fetched_urls.get(index),
        None if fetched_urls.len() == 1 => fetched_urls.first(),
        None => None,
    }
    .map(String::as_str)
}

/// The sources an OpenAI message item cites, in annotation order and unique
/// by URL. The cited text is the annotated span of the output text.
fn openai_citations(item: &Value) -> Vec<api::CitationView> {
    let mut seen = BTreeSet::new();
    let text = llm_clients::content::openai_completion_message(item);
    let root_annotations = item
        .get("annotations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|annotation| (text.as_deref(), annotation));
    let part_annotations = item
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some("output_text" | "text")
            )
        })
        .flat_map(|part| {
            let text = part.get("text").and_then(Value::as_str);
            part.get("annotations")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(move |annotation| (text, annotation))
        });
    root_annotations
        .chain(part_annotations)
        .filter_map(|(text, annotation)| {
            if annotation.get("type").and_then(Value::as_str) != Some("url_citation") {
                return None;
            }
            let citation = annotation.get("url_citation").unwrap_or(annotation);
            let url = citation.get("url").and_then(Value::as_str)?;
            if !seen.insert(url.to_owned()) {
                return None;
            }
            let cited_text = text.and_then(|text| openai_annotated_span(text, citation));
            citation_view(
                url,
                citation.get("title").and_then(Value::as_str),
                cited_text.as_deref(),
            )
        })
        .collect()
}

fn openai_annotated_span(text: &str, annotation: &Value) -> Option<String> {
    let start = usize::try_from(annotation.get("start_index")?.as_u64()?).ok()?;
    let end = usize::try_from(annotation.get("end_index")?.as_u64()?).ok()?;
    if start >= end {
        return None;
    }
    let cited = text
        .chars()
        .skip(start)
        .take(end - start)
        .collect::<String>();
    (!cited.is_empty()).then_some(cited)
}

/// Every failure the harness records carries a message. This is for a message that
/// cannot be read back; the kind is on the event already.
const UNREADABLE_RUN_FAILURE_MESSAGE: &str = "the run failed and its message could not be read";

/// The entries a failure is about, under the ids the context shows them by.
fn run_failure_entry_ids(failure: &RunFailure) -> Vec<String> {
    failure.entry_ids.iter().copied().map(api_item_id).collect()
}

fn run_failure_kind_to_api(kind: RunFailureKind) -> RunFailureKindView {
    match kind {
        RunFailureKind::ContextFailure => RunFailureKindView::ContextFailure,
        RunFailureKind::ModelFailure => RunFailureKindView::ModelFailure,
        RunFailureKind::RequestRejected => RunFailureKindView::RequestRejected,
        RunFailureKind::OutputTruncated => RunFailureKindView::OutputTruncated,
        RunFailureKind::ContentFiltered => RunFailureKindView::ContentFiltered,
        RunFailureKind::LimitExceeded => RunFailureKindView::LimitExceeded,
        RunFailureKind::Internal => RunFailureKindView::Internal,
    }
}

fn session_integration_to_api(state: &CoreAgentState) -> Option<SessionIntegrationView> {
    let version = state.workflow_tools.declaration_version?;
    Some(SessionIntegrationInput {
        version,
        lifecycle_controller: state.workflow_tools.lifecycle_controller.as_ref().map(
            |controller| WorkflowEndpointInput {
                workflow_id: controller.workflow_id.clone(),
                workflow_kind: controller.workflow_kind.clone(),
            },
        ),
        tools: state
            .workflow_tools
            .bindings
            .iter()
            .filter(|(tool_id, _)| !state.workflow_tools.system_binding_ids.contains(*tool_id))
            .filter_map(|(_, binding)| workflow_tool_declaration_to_api(binding))
            .collect(),
    })
}

fn workflow_tool_declaration_to_api(
    binding: &harness::WorkflowToolBinding,
) -> Option<WorkflowToolDeclarationInput> {
    Some(WorkflowToolDeclarationInput {
        definition: WorkflowToolDefinitionInput {
            workflow_tool_id: binding.definition.workflow_tool_id.as_str().to_owned(),
            schema_revision: binding.definition.schema_revision,
            semantic_type: binding.definition.semantic_type.clone(),
            tool: WorkflowToolSpecInput {
                name: binding.definition.tool.id.as_str().to_owned(),
                kind: match &binding.definition.tool.kind {
                    harness::ToolKind::Function(function) => WorkflowToolKindInput::Function {
                        description_ref: function
                            .description_ref
                            .as_ref()
                            .map(|value| value.as_str().to_owned()),
                        input_schema_ref: function.input_schema_ref.as_str().to_owned(),
                        output_schema_ref: function
                            .output_schema_ref
                            .as_ref()
                            .map(|value| value.as_str().to_owned()),
                        strict: function.strict,
                        provider_options_ref: function
                            .provider_options_ref
                            .as_ref()
                            .map(|value| value.as_str().to_owned()),
                    },
                    _ => return None,
                },
                parallelism: tool_parallelism_to_api(binding.definition.tool.parallelism),
            },
        },
        target: match &binding.target {
            harness::WorkflowToolTarget::Bound { receiver, dispatch } => {
                WorkflowToolTargetInput::Bound {
                    receiver: WorkflowEndpointInput {
                        workflow_id: receiver.workflow_id.clone(),
                        workflow_kind: receiver.workflow_kind.clone(),
                    },
                    dispatch: match dispatch {
                        harness::BoundWorkflowToolDispatch::Pull => {
                            BoundWorkflowToolDispatchInput::Pull
                        }
                        harness::BoundWorkflowToolDispatch::Push => {
                            BoundWorkflowToolDispatchInput::Push
                        }
                    },
                }
            }
            harness::WorkflowToolTarget::Start { start } => WorkflowToolTargetInput::Start {
                start: WorkflowStartRefInput {
                    recipe_format: start.recipe_format,
                    recipe_revision: start.recipe_revision,
                    recipe_ref: start.recipe_ref.as_str().to_owned(),
                    recipe_fingerprint: start.recipe_fingerprint.clone(),
                },
            },
        },
        completion: match &binding.completion {
            harness::WorkflowToolCompletion::Accepted => WorkflowToolCompletionInput::Accepted,
            harness::WorkflowToolCompletion::Joined {
                reply_schema_ref,
                deadline_after_ms,
            } => WorkflowToolCompletionInput::Joined {
                reply_schema_ref: reply_schema_ref
                    .as_ref()
                    .map(|value| value.as_str().to_owned()),
                deadline_after_ms: *deadline_after_ms,
            },
            harness::WorkflowToolCompletion::Promises {
                reply_schema_ref,
                deadline_after_ms,
                max_promises,
                key_source,
            } => WorkflowToolCompletionInput::Promises {
                reply_schema_ref: reply_schema_ref
                    .as_ref()
                    .map(|value| value.as_str().to_owned()),
                deadline_after_ms: *deadline_after_ms,
                max_promises: *max_promises,
                key_source: match key_source {
                    harness::WorkflowToolCompletionKeySource::Reply => {
                        WorkflowToolCompletionKeySourceInput::Reply
                    }
                    harness::WorkflowToolCompletionKeySource::StringArray { pointer } => {
                        WorkflowToolCompletionKeySourceInput::StringArray {
                            pointer: pointer.clone(),
                        }
                    }
                    harness::WorkflowToolCompletionKeySource::ArrayItemField { pointer, field } => {
                        WorkflowToolCompletionKeySourceInput::ArrayItemField {
                            pointer: pointer.clone(),
                            field: field.clone(),
                        }
                    }
                    harness::WorkflowToolCompletionKeySource::ArrayIndices { pointer, prefix } => {
                        WorkflowToolCompletionKeySourceInput::ArrayIndices {
                            pointer: pointer.clone(),
                            prefix: prefix.clone(),
                        }
                    }
                },
            },
        },
    })
}

#[derive(Clone, Debug)]
struct ProjectedToolResult {
    output: Option<String>,
    output_ref: String,
    output_preview_truncated: bool,
    is_error: bool,
    status: ToolItemStatus,
    media: Vec<ToolCallMediaView>,
}

fn tool_call_media_view(entry: &ContextEntry) -> ToolCallMediaView {
    let mime = entry.content.media_type.clone().unwrap_or_default();
    ToolCallMediaView {
        blob_ref: entry.content.content_ref.as_str().to_owned(),
        kind: media_kind_for_mime(&mime),
        mime,
        name: harness::media::media_preview_name(entry.preview.as_deref()),
    }
}

pub struct CoreAgentProjection<'a> {
    entries: &'a [CoreAgentEntry],
}

impl<'a> CoreAgentProjection<'a> {
    pub fn new(entries: &'a [CoreAgentEntry]) -> Self {
        Self { entries }
    }

    pub fn entries(&self) -> &'a [CoreAgentEntry] {
        self.entries
    }

    /// Select committed context entries belonging to a run.
    pub fn context_entries_for_run(&self, run_id: RunId) -> Vec<&'a ContextEntry> {
        let mut seen = BTreeSet::new();
        self.entries
            .iter()
            .filter_map(|entry| {
                let CoreAgentEvent::Context(ContextEvent::EntriesApplied { entries, .. }) =
                    &entry.event
                else {
                    return None;
                };
                Some(
                    entries
                        .iter()
                        .filter(|entry| context_entry_run_id(entry) == Some(run_id)),
                )
            })
            .flatten()
            .filter(|entry| seen.insert(entry.entry_id))
            .collect()
    }
}

pub fn context_entry_run_id(entry: &ContextEntry) -> Option<RunId> {
    match &entry.source {
        ContextEntrySource::RunInput { run_id, .. }
        | ContextEntrySource::Steering { run_id, .. }
        | ContextEntrySource::AssistantOutput { run_id, .. }
        | ContextEntrySource::InteractionResponse { run_id, .. }
        | ContextEntrySource::Tool { run_id, .. }
        | ContextEntrySource::Reasoning { run_id, .. } => Some(*run_id),
        ContextEntrySource::ContextEdit | ContextEntrySource::Runtime { .. } => None,
    }
}

pub fn decode_stored_entry(
    codec: &CoreAgentCodec,
    entry: &StoredSessionEntry,
) -> Result<CoreAgentEntry, AgentApiError> {
    codec
        .decode_entry(entry)
        .map_err(|error| AgentApiError::internal(error.to_string()))
}

pub fn event_page_limit(limit: Option<u32>) -> Result<usize, AgentApiError> {
    let limit = limit.unwrap_or(DEFAULT_EVENT_PAGE_LIMIT);
    if limit == 0 || limit > MAX_EVENT_PAGE_LIMIT {
        return Err(AgentApiError::invalid_request(format!(
            "session/events/read limit must be between 1 and {MAX_EVENT_PAGE_LIMIT}"
        )));
    }
    usize::try_from(limit)
        .map_err(|_| AgentApiError::invalid_request("session/events/read limit is too large"))
}

pub fn event_cursor(seq: EventSeq) -> EventCursor {
    EventCursor { seq: seq.as_u64() }
}

pub fn started_run_id(entries: &[CoreAgentEntry]) -> Option<RunId> {
    entries.iter().find_map(|entry| match &entry.event {
        CoreAgentEvent::Run(RunEvent::Started { run_id, .. }) => Some(*run_id),
        _ => None,
    })
}

pub fn context_entry_source_to_api(source: &ContextEntrySource) -> ContextEntrySourceView {
    match source {
        ContextEntrySource::ContextEdit => ContextEntrySourceView::ContextEdit,
        ContextEntrySource::RunInput {
            run_id,
            input_index,
        } => ContextEntrySourceView::RunInput {
            run_id: api_run_id(*run_id),
            input_index: *input_index,
        },
        ContextEntrySource::Steering {
            run_id,
            steering_id,
            input_index,
        } => ContextEntrySourceView::Steering {
            run_id: api_run_id(*run_id),
            steering_id: api_steering_id(*steering_id),
            input_index: *input_index,
        },
        ContextEntrySource::AssistantOutput { run_id, turn_id } => {
            ContextEntrySourceView::AssistantOutput {
                run_id: api_run_id(*run_id),
                turn_id: api_turn_id(*turn_id),
            }
        }
        ContextEntrySource::InteractionResponse {
            run_id,
            interaction_id,
        } => ContextEntrySourceView::InteractionResponse {
            run_id: api_run_id(*run_id),
            interaction_id: interaction_id.as_str().to_owned(),
        },
        ContextEntrySource::Tool {
            run_id,
            turn_id,
            batch_id,
        } => ContextEntrySourceView::Tool {
            run_id: api_run_id(*run_id),
            turn_id: api_turn_id(*turn_id),
            batch_id: batch_id.map(api_tool_batch_id),
        },
        ContextEntrySource::Reasoning { run_id, turn_id } => ContextEntrySourceView::Reasoning {
            run_id: api_run_id(*run_id),
            turn_id: api_turn_id(*turn_id),
        },
        ContextEntrySource::Runtime { label } => ContextEntrySourceView::Runtime {
            label: label.clone(),
        },
    }
}

pub fn api_run_id(run_id: RunId) -> String {
    format!("run_{}", run_id.as_u64())
}

fn promise_source_to_api(source: &harness::PromiseSource) -> api::PromiseSourceKind {
    match source {
        harness::PromiseSource::Timer { .. } => api::PromiseSourceKind::Timer,
        harness::PromiseSource::Workflow { .. } => api::PromiseSourceKind::Workflow,
        harness::PromiseSource::Process { .. } => api::PromiseSourceKind::Command,
    }
}

fn attribution(value: Option<&harness::Attribution>) -> Option<api::Attribution> {
    Some(match value?.clone() {
        harness::Attribution::Actor { id } => api::Attribution::Actor { id },
        harness::Attribution::Token { name } => api::Attribution::Token { name },
        harness::Attribution::Local => api::Attribution::Local,
        harness::Attribution::Internal { component, cause } => {
            api::Attribution::Internal { component, cause }
        }
        harness::Attribution::Session { session_id, run_id } => {
            api::Attribution::Session { session_id, run_id }
        }
    })
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

pub fn api_steering_id(steering_id: SteeringId) -> String {
    format!("steering_{}", steering_id.as_u64())
}

pub fn api_item_id(entry_id: ContextEntryId) -> String {
    format!("item_{}", entry_id.as_u64())
}

pub fn parse_api_run_id(value: &str) -> Result<RunId, AgentApiError> {
    let raw = value.strip_prefix("run_").ok_or_else(|| {
        AgentApiError::invalid_request(format!("run id must use run_<number> form: {value}"))
    })?;
    raw.parse::<u64>()
        .map(RunId::new)
        .map_err(|error| AgentApiError::invalid_request(format!("invalid run id {value}: {error}")))
}

pub fn parse_api_item_id(value: &str) -> Result<ContextEntryId, AgentApiError> {
    let raw = value.strip_prefix("item_").ok_or_else(|| {
        AgentApiError::invalid_request(format!("item id must use item_<number> form: {value}"))
    })?;
    raw.parse::<u64>()
        .map(ContextEntryId::new)
        .map_err(|error| {
            AgentApiError::invalid_request(format!("invalid item id {value}: {error}"))
        })
}

pub fn api_turn_id(turn_id: TurnId) -> String {
    format!("turn_{}", turn_id.as_u64())
}

pub fn api_tool_batch_id(batch_id: ToolBatchId) -> String {
    format!("tool_batch_{}", batch_id.as_u64())
}

fn context_event_revision(base_revision: u64) -> Result<u64, AgentApiError> {
    base_revision
        .checked_add(1)
        .ok_or_else(|| AgentApiError::internal("context event revision overflow"))
}

fn tool_event_revision(base_revision: u64) -> Result<u64, AgentApiError> {
    base_revision
        .checked_add(1)
        .ok_or_else(|| AgentApiError::internal("tool event revision overflow"))
}

fn context_removal_reason_to_api(reason: &ContextRemovalReason) -> api::ContextRemovalReason {
    match reason {
        ContextRemovalReason::ProviderCompacted => api::ContextRemovalReason::ProviderCompacted,
        ContextRemovalReason::InputRejected => api::ContextRemovalReason::InputRejected,
    }
}

fn context_compaction_to_api(state: &CoreAgentState) -> Option<api::ContextCompactionView> {
    use api::{
        ContextCompactionMode as Mode, ContextCompactionStrategy as Strategy,
        ContextCompactionThresholdSource as Source,
    };
    let config = state.lifecycle.config.as_ref()?;
    // The policy the planner applies, so the view shows what the session does.
    let harness::EffectiveCompaction {
        policy,
        source: policy_source,
    } = harness::effective_compaction_policy(state)?;
    let requested = match policy {
        CompactionPolicy::ProviderTriggered { .. } => Mode::ProviderTriggered,
        CompactionPolicy::ProviderStandalone { .. } => Mode::ProviderStandalone,
        CompactionPolicy::Disabled => Mode::Disabled,
    };
    let signed_window = state.context.entries.iter().any(|entry| entry.content.provider_kind.as_deref() == Some(harness::ANTHROPIC_MESSAGES_COMPACTION_PROVIDER_KIND)
        && matches!(entry.kind, ContextEntryKind::ProviderOpaque) && matches!(&entry.source, ContextEntrySource::Runtime { label } if label == harness::STANDALONE_COMPACTION_SOURCE));
    let effective = if requested == Mode::ProviderTriggered && signed_window {
        Mode::ProviderStandalone
    } else {
        requested
    };
    let model = state
        .runs
        .active
        .as_ref()
        .and_then(|run| run.run_config.model_override.as_ref())
        .or(state.context.last_generation_model())
        .unwrap_or(&config.model);
    let strategy = match (effective, &model.api_kind) {
        (Mode::Disabled, _) => Strategy::Disabled,
        (Mode::ProviderTriggered, _) => Strategy::ProviderTriggered,
        (_, ProviderApiKind::OpenAiCompletions) => Strategy::ModelSummary,
        _ => Strategy::NativePreferred,
    };
    let input_limit_tokens = harness::compaction_input_limit_tokens(state);
    let override_threshold = match policy {
        CompactionPolicy::ProviderTriggered {
            compact_threshold_tokens,
        }
        | CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens,
            ..
        } => compact_threshold_tokens,
        CompactionPolicy::Disabled => None,
    };
    let (compact_threshold_tokens, source) = if effective == Mode::Disabled {
        (None, Source::Disabled)
    } else if let Some(threshold) = override_threshold {
        (Some(threshold), Source::Override)
    } else if effective == Mode::ProviderTriggered {
        (None, Source::ProviderDefault)
    } else if let Some(limit) = input_limit_tokens {
        (Some(limit.saturating_mul(4) / 5), Source::InputCapacity)
    } else {
        (None, Source::ContextLengthError)
    };
    let mode_source = match policy_source {
        harness::CompactionModeSource::Session => api::ContextCompactionModeSource::Session,
        harness::CompactionModeSource::Model => api::ContextCompactionModeSource::Model,
        harness::CompactionModeSource::Engine => api::ContextCompactionModeSource::Engine,
    };
    Some(api::ContextCompactionView {
        requested_mode: requested,
        mode_source,
        effective_mode: effective,
        effective_strategy: strategy,
        compact_threshold_tokens,
        threshold_source: source,
        input_limit_tokens,
        observed_tokens: state.context.observed_tokens(),
        pending: state.context.compaction.is_pending(),
        queued: state.context.compaction.is_queued(),
        recovery_attempts: state
            .runs
            .active
            .as_ref()
            .map_or(0, |run| run.context_recovery.attempts),
    })
}

fn context_compaction_trigger_to_api(
    trigger: ContextCompactionTrigger,
) -> api::ContextCompactionTrigger {
    match trigger {
        ContextCompactionTrigger::Manual => api::ContextCompactionTrigger::Manual,
        ContextCompactionTrigger::HighWatermark => api::ContextCompactionTrigger::HighWatermark,
        ContextCompactionTrigger::ContextLimit => api::ContextCompactionTrigger::ContextLimit,
    }
}

fn context_compaction_status_to_api(
    status: ContextCompactionStatus,
) -> api::ContextCompactionStatus {
    match status {
        ContextCompactionStatus::Succeeded => api::ContextCompactionStatus::Succeeded,
        ContextCompactionStatus::Failed => api::ContextCompactionStatus::Failed,
    }
}

/// The model facts a run recorded. An active run holds them in state, and so does a
/// queued one that was accepted with them. A finished run keeps none there, so they come
/// from its own events, which every page of a run's events keeps.
fn run_model_facts<'a>(
    state: &'a CoreAgentState,
    entries: &'a [CoreAgentEntry],
    run_id: RunId,
) -> Option<&'a harness::RunModelFacts> {
    if let Some(run) = state
        .runs
        .active
        .as_ref()
        .filter(|run| run.run_id == run_id)
    {
        return Some(&run.model_facts);
    }
    if let Some(run) = state.runs.queued.iter().find(|run| run.run_id == run_id) {
        return Some(&run.model_facts);
    }
    recorded_run_facts(entries, run_id)
}

/// The model facts among a run's `entries`: on its prepared event, or on its accepted
/// event if it was ready then.
fn recorded_run_facts(
    entries: &[CoreAgentEntry],
    run_id: RunId,
) -> Option<&harness::RunModelFacts> {
    let mut facts = None;
    for entry in entries {
        match &entry.event {
            CoreAgentEvent::Run(harness::RunEvent::Accepted(run)) if run.run_id == run_id => {
                facts = Some(&run.model_facts);
            }
            CoreAgentEvent::Run(harness::RunEvent::Prepared {
                run_id: prepared,
                model_facts,
                ..
            }) if *prepared == run_id => return Some(model_facts),
            _ => {}
        }
    }
    facts
}

/// `None` when the run recorded nothing, as every run from before model facts did.
fn run_model_facts_to_api(facts: &harness::RunModelFacts) -> Option<api::RunModelFactsView> {
    if facts.is_empty() {
        return None;
    }
    Some(api::RunModelFactsView {
        input_limit_tokens: facts.input_limit_tokens,
        input_types: facts
            .input_types
            .as_ref()
            .map(|types| types.iter().copied().map(model_input_type_to_api).collect()),
        defaults: model_setting_defaults_to_api(&facts.model_defaults),
    })
}

fn model_input_type_to_api(input_type: harness::ModelInputType) -> api::ModelInputType {
    match input_type {
        harness::ModelInputType::Text => api::ModelInputType::Text,
        harness::ModelInputType::Image => api::ModelInputType::Image,
        harness::ModelInputType::Pdf => api::ModelInputType::Pdf,
        harness::ModelInputType::Audio => api::ModelInputType::Audio,
    }
}

fn model_setting_defaults_to_api(
    defaults: &harness::ModelSettingDefaults,
) -> api::ModelSettingDefaultsView {
    api::ModelSettingDefaultsView {
        reasoning_effort: defaults.reasoning_effort.clone(),
        max_output_tokens: defaults.max_output_tokens,
        compaction: defaults.compaction.as_ref().map(compaction_policy_to_api),
    }
}

fn compaction_policy_to_api(policy: &CompactionPolicy) -> api::CompactionPolicy {
    match policy {
        CompactionPolicy::Disabled => api::CompactionPolicy::Disabled,
        CompactionPolicy::ProviderTriggered {
            compact_threshold_tokens,
        } => api::CompactionPolicy::ProviderTriggered {
            compact_threshold_tokens: *compact_threshold_tokens,
        },
        CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens,
            target_tokens,
        } => api::CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens: *compact_threshold_tokens,
            target_tokens: *target_tokens,
        },
    }
}

pub fn event_joins_to_api(joins: &CoreAgentJoins) -> EventJoinsView {
    EventJoinsView {
        run_id: joins.run_id.map(api_run_id),
        turn_id: joins.turn_id.map(api_turn_id),
        tool_batch_id: joins.tool_batch_id.map(api_tool_batch_id),
        tool_call_id: joins
            .tool_call_id
            .as_ref()
            .map(|call_id| call_id.as_str().to_owned()),
        submission_id: joins
            .submission_id
            .as_ref()
            .map(|submission_id| submission_id.as_str().to_owned()),
    }
}

pub fn session_lifecycle_status(state: &CoreAgentState) -> api::SessionLifecycleStatus {
    match state.lifecycle.status {
        CoreAgentStatus::New => api::SessionLifecycleStatus::New,
        CoreAgentStatus::Open => api::SessionLifecycleStatus::Open,
        CoreAgentStatus::Closed => api::SessionLifecycleStatus::Closed,
    }
}

/// What the session is doing now, from its state. Lists read the stored
/// projection, which follows the same park: waiting from `RunParked` until the
/// run leaves it.
pub fn session_activity(state: &CoreAgentState) -> api::SessionActivity {
    match (&state.lifecycle.status, state.runs.active.as_ref()) {
        (CoreAgentStatus::Open, Some(run))
            if run.status == RunStatus::Parked && run.open_interactions().next().is_some() =>
        {
            api::SessionActivity::Waiting
        }
        (CoreAgentStatus::Open, Some(_)) => api::SessionActivity::Working,
        _ => api::SessionActivity::Idle,
    }
}

/// The stored list projection of a session's activity.
pub fn record_activity(record: &harness::storage::SessionRecord) -> api::SessionActivity {
    match record.activity {
        harness::storage::SessionActivity::Idle => api::SessionActivity::Idle,
        harness::storage::SessionActivity::Working => api::SessionActivity::Working,
        harness::storage::SessionActivity::Waiting => api::SessionActivity::Waiting,
    }
}

pub fn core_run_status_to_api_status(status: RunStatus) -> ApiRunStatus {
    match status {
        RunStatus::Running => ApiRunStatus::Running,
        RunStatus::Parked => ApiRunStatus::Parked,
        RunStatus::Cancelling => ApiRunStatus::Cancelling,
        RunStatus::Completed => ApiRunStatus::Completed,
        RunStatus::Failed => ApiRunStatus::Failed,
        RunStatus::Cancelled => ApiRunStatus::Cancelled,
    }
}

pub fn core_tool_status_to_api_status(status: ToolCallStatus) -> ToolItemStatus {
    match status {
        ToolCallStatus::Accepted => ToolItemStatus::Requested,
        ToolCallStatus::Pending => ToolItemStatus::Running,
        ToolCallStatus::Succeeded => ToolItemStatus::Succeeded,
        ToolCallStatus::Failed => ToolItemStatus::Failed,
        ToolCallStatus::Cancelled => ToolItemStatus::Cancelled,
        ToolCallStatus::Unavailable => ToolItemStatus::Unavailable,
    }
}

pub fn model_to_api(model: &ModelSelection) -> ModelConfig {
    ModelConfig {
        provider_id: model.provider_id.clone(),
        api_kind: api_kind_to_str(&model.api_kind).to_owned(),
        model: model.model.clone(),
    }
}

/// The configuration that a session's runs use. A tool choice is left out, because the API
/// does not have one.
pub fn active_config_to_api(config: &SessionConfig) -> api::ActiveConfig {
    let options = &config.options;
    let tools = &config.tools;
    api::ActiveConfig {
        model: api::AgentModel {
            options: api::ModelOptions {
                reasoning_effort: options.reasoning_effort.clone(),
                max_output_tokens: options.max_output_tokens,
                processing_tier: options.processing_tier.map(processing_tier_to_api),
                parallel_tool_use: options.parallel_tool_use,
                input_limit_tokens: options.input_limit_tokens,
                compaction: options.compaction.as_ref().map(compaction_policy_to_api),
            },
            ..model_to_api(&config.model).into()
        },
        environment: config
            .environment
            .as_ref()
            .map(|environment| api::SessionEnvironment {
                environment_id: Some(environment.environment_id.clone()),
                directory: environment.directory.clone(),
            }),
        environment_use: config.environment_use.as_ref().map(|environment_use| {
            api::EnvironmentUse {
                access: environment_access_to_api(environment_use.access),
                instructions: environment_use.instructions,
                skills: environment_use.skills,
                mcp_servers: environment_use.mcp_servers,
            }
        }),
        workspaces: config
            .workspaces
            .as_ref()
            .map(|workspaces| api::Workspaces {
                attached: workspaces
                    .attached
                    .iter()
                    .map(|attachment| api::WorkspaceAttachment {
                        path: attachment.path.clone(),
                        workspace_id: attachment.workspace_id.clone(),
                        access: match attachment.access {
                            harness::WorkspaceAccess::Read => api::WorkspaceAccess::Read,
                            harness::WorkspaceAccess::Edit => api::WorkspaceAccess::Edit,
                        },
                    })
                    .collect(),
                instructions: workspaces.instructions,
                skills: workspaces.skills,
            }),
        mcp_servers: config.mcp_servers.clone(),
        agents: config.agents.as_ref().map(|agents| api::Agents {
            profiles: selection_to_api(&agents.profiles),
            installed: selection_to_api(&agents.installed),
            reach: agents
                .reach
                .map(|harness::SelectAll::All| api::SelectAll::All),
            configure: agents.configure,
            configure_self: agents.configure_self,
            max_depth: Some(agents.limits.max_depth),
            max_concurrent: Some(agents.limits.max_concurrent),
            run_timeout_ms: agents.limits.run_timeout_ms,
        }),
        universe: config
            .universe
            .as_ref()
            .map(|universe| api::UniverseLookup {
                environments: selection_to_api(&universe.environments),
                mcp_servers: selection_to_api(&universe.mcp_servers),
                workspaces: selection_to_api(&universe.workspaces),
            }),
        models: selection_to_api(&config.models),
        tools: api::Tools {
            web_fetch: tools.web_fetch,
            web_search: tools.web_search.as_ref().map(|search| api::WebSearch {
                allowed_domains: search.allowed_domains.clone(),
                blocked_domains: search.blocked_domains.clone(),
            }),
            timers: tools.timers,
            code_mode: tools.code_mode.map(|code_mode| api::CodeMode {
                timeout_ms: Some(code_mode.timeout_ms),
                max_tool_calls: Some(code_mode.max_tool_calls),
            }),
        },
    }
}

fn selection_to_api(selection: &harness::Selection) -> api::Selection {
    match selection {
        harness::Selection::All(_) => api::Selection::ALL,
        harness::Selection::Listed(ids) => api::Selection::Listed(ids.clone()),
    }
}

/// What a configuration was made from.
pub fn config_origin_to_api(origin: &harness::ConfigOrigin) -> api::ConfigOriginView {
    api::ConfigOriginView {
        config_revision: origin.config_revision,
        profile_id: origin
            .profile_id
            .as_ref()
            .and_then(|id| api::ProfileId::try_new(id.clone()).ok()),
        profile_revision: origin.profile_revision,
    }
}

fn processing_tier_to_api(tier: harness::ModelProcessingTier) -> api::ModelProcessingTier {
    match tier {
        harness::ModelProcessingTier::Standard => api::ModelProcessingTier::Standard,
        harness::ModelProcessingTier::Fast => api::ModelProcessingTier::Fast,
        harness::ModelProcessingTier::Flex => api::ModelProcessingTier::Flex,
    }
}

pub fn environment_access_to_api(access: harness::EnvironmentAccess) -> api::EnvironmentAccess {
    match access {
        harness::EnvironmentAccess::Read => api::EnvironmentAccess::Read,
        harness::EnvironmentAccess::Edit => api::EnvironmentAccess::Edit,
        harness::EnvironmentAccess::Exec => api::EnvironmentAccess::Exec,
    }
}

/// Project the stored source of the current session name.
pub fn display_name_source_to_api(
    source: harness::storage::DisplayNameSource,
) -> api::DisplayNameSource {
    use harness::storage::DisplayNameSource;
    match source {
        DisplayNameSource::User => api::DisplayNameSource::User,
        DisplayNameSource::Agent => api::DisplayNameSource::Agent,
        DisplayNameSource::System => api::DisplayNameSource::System,
    }
}

/// Project a session record's delegation provenance for API views.
pub fn session_origin_to_api(
    origin: &harness::storage::SessionOrigin,
) -> Result<api::SessionOriginView, AgentApiError> {
    Ok(api::SessionOriginView {
        kind: match origin.kind {
            harness::storage::SessionOriginKind::Subagent => api::SessionOriginKind::Subagent,
        },
        parent_session_id: origin.parent_session_id.as_str().to_owned(),
        parent_run_id: format!("run_{}", origin.parent_run_id),
        root_session_id: origin.root_session_id.as_str().to_owned(),
        depth: origin.depth,
        invocation_id: origin.invocation_id.clone(),
        agent: match &origin.agent {
            harness::storage::SubagentOriginAgent::Profile {
                profile_id,
                profile_revision,
            } => api::SubagentAgentPin::Profile {
                profile_id: api::ProfileId::try_new(profile_id.clone())
                    .map_err(|e| AgentApiError::internal(e.to_string()))?,
                revision: *profile_revision,
            },
            harness::storage::SubagentOriginAgent::External { external } => {
                api::SubagentAgentPin::External {
                    external: api::SubagentEnvironmentAgent {
                        agent_id: external.agent_id.clone(),
                        environment_id: external.environment_id.clone(),
                    },
                }
            }
            harness::storage::SubagentOriginAgent::Config { config_revision } => {
                api::SubagentAgentPin::Config {
                    config_revision: *config_revision,
                }
            }
        },
        limits: subagent_limits_to_api(origin.limits),
    })
}

pub fn subagent_limits_to_api(limits: harness::SubagentLimits) -> api::SubagentLimitsView {
    api::SubagentLimitsView {
        max_depth: limits.max_depth,
        max_concurrent: limits.max_concurrent,
        run_timeout_ms: limits.run_timeout_ms,
    }
}

fn remote_mcp_approval_to_api(
    policy: &harness::RemoteMcpApprovalPolicy,
) -> api::RemoteMcpApprovalPolicy {
    match policy {
        harness::RemoteMcpApprovalPolicy::Always => api::RemoteMcpApprovalPolicy::Always,
        harness::RemoteMcpApprovalPolicy::Never => api::RemoteMcpApprovalPolicy::Never,
    }
}

fn active_tools_to_api(
    revision: u64,
    tools: &BTreeMap<harness::ToolId, ToolSpec>,
) -> ActiveToolsView {
    ActiveToolsView {
        revision,
        tools: tools.values().map(tool_to_api).collect(),
    }
}

fn tool_to_api(tool: &ToolSpec) -> ToolView {
    ToolView {
        tool_id: tool.id.as_str().to_owned(),
        kind: tool_kind_to_api(&tool.kind),
        parallelism: tool_parallelism_to_api(tool.parallelism),
    }
}

fn tool_kind_to_api(kind: &ToolKind) -> ToolKindView {
    match kind {
        ToolKind::Builtin(builtin) => ToolKindView::Builtin {
            settings: builtin.settings.clone(),
        },
        ToolKind::Function(function) => ToolKindView::Function {
            description_ref: function
                .description_ref
                .as_ref()
                .map(|blob_ref| blob_ref.as_str().to_owned()),
            input_schema_ref: function.input_schema_ref.as_str().to_owned(),
            output_schema_ref: function
                .output_schema_ref
                .as_ref()
                .map(|blob_ref| blob_ref.as_str().to_owned()),
            strict: function.strict,
            provider_options_ref: function
                .provider_options_ref
                .as_ref()
                .map(|blob_ref| blob_ref.as_str().to_owned()),
        },
        ToolKind::ProviderNative(native) => ToolKindView::ProviderNative {
            api_kind: api_kind_to_str(&native.api_kind).to_owned(),
            native_tool_ref: native.native_tool_ref.as_str().to_owned(),
            execution: match native.execution {
                harness::ProviderNativeToolExecution::ProviderHosted => {
                    ProviderNativeToolExecutionView::ProviderHosted
                }
                harness::ProviderNativeToolExecution::ClientEffect => {
                    ProviderNativeToolExecutionView::ClientEffect
                }
            },
        },
        ToolKind::RemoteMcp(remote_mcp) => ToolKindView::RemoteMcp {
            server_id: remote_mcp.server_id.clone(),
            server_label: remote_mcp.server_label.clone(),
            description_ref: remote_mcp
                .description_ref
                .as_ref()
                .map(|blob_ref| blob_ref.as_str().to_owned()),
            allowed_tools: remote_mcp.allowed_tools.clone(),
            approval: remote_mcp_approval_to_api(&remote_mcp.approval),
            defer_loading: remote_mcp.defer_loading,
        },
    }
}

fn tool_parallelism_to_api(parallelism: ToolParallelism) -> ToolParallelismView {
    match parallelism {
        ToolParallelism::Exclusive => ToolParallelismView::Exclusive,
        ToolParallelism::ParallelSafe => ToolParallelismView::ParallelSafe,
    }
}

pub fn api_kind_to_str(api_kind: &ProviderApiKind) -> &'static str {
    match api_kind {
        ProviderApiKind::OpenAiResponses => "openai:responses",
        ProviderApiKind::AnthropicMessages => "anthropic:messages",
        ProviderApiKind::OpenAiCompletions => "openai:completions",
    }
}

pub fn api_kind_from_str(value: &str) -> Result<ProviderApiKind, AgentApiError> {
    match value {
        "openai:responses" => Ok(ProviderApiKind::OpenAiResponses),
        "anthropic:messages" => Ok(ProviderApiKind::AnthropicMessages),
        "openai:completions" => Ok(ProviderApiKind::OpenAiCompletions),
        _ => Err(AgentApiError::invalid_request(format!(
            "unsupported provider api kind: {value}"
        ))),
    }
}

pub fn project_context_entry_inputs(input: &[ContextEntryInput]) -> Vec<ContextEntryInputView> {
    input
        .iter()
        .map(|entry| ContextEntryInputView {
            kind: context_entry_kind_to_api(&entry.kind),
            content: content_ref_to_api(&entry.content),
            origin: entry.origin.clone(),
            provenance_ref: entry
                .provenance_ref
                .as_ref()
                .map(|reference| reference.as_str().to_owned()),
            preview: entry.preview.clone(),

            token_estimate: entry.token_estimate.as_ref().map(token_estimate_to_api),
        })
        .collect()
}

fn context_entry_kind_to_api(kind: &ContextEntryKind) -> ContextEntryKindView {
    match kind {
        ContextEntryKind::Message { role } => ContextEntryKindView::Message {
            role: context_message_role_to_api(role),
        },
        ContextEntryKind::Instructions => ContextEntryKindView::Instructions,
        ContextEntryKind::Catalog { title } => ContextEntryKindView::Catalog {
            title: title.clone(),
        },
        ContextEntryKind::ToolCall { call_id, name } => ContextEntryKindView::ToolCall {
            call_id: call_id.as_str().to_owned(),
            name: name.as_str().to_owned(),
        },
        ContextEntryKind::ToolResult { call_id, is_error } => ContextEntryKindView::ToolResult {
            call_id: call_id.as_str().to_owned(),
            is_error: *is_error,
        },
        ContextEntryKind::ReasoningState => ContextEntryKindView::ReasoningState,
        ContextEntryKind::ProviderOpaque => ContextEntryKindView::ProviderOpaque,
        ContextEntryKind::McpApprovalResponse { approve, .. } => {
            ContextEntryKindView::McpApprovalResponse { approve: *approve }
        }
    }
}

fn context_message_role_to_api(role: &ContextMessageRole) -> ContextMessageRoleView {
    match role {
        ContextMessageRole::User => ContextMessageRoleView::User,
        ContextMessageRole::Assistant => ContextMessageRoleView::Assistant,
    }
}

fn token_estimate_to_api(estimate: &harness::TokenEstimate) -> TokenEstimateView {
    TokenEstimateView {
        tokens: estimate.tokens,
        quality: token_estimate_quality_to_api(estimate.quality),
    }
}

fn token_estimate_quality_to_api(
    quality: harness::TokenEstimateQuality,
) -> TokenEstimateQualityView {
    match quality {
        harness::TokenEstimateQuality::Exact => TokenEstimateQualityView::Exact,
        harness::TokenEstimateQuality::ProviderCounted => TokenEstimateQualityView::ProviderCounted,
        harness::TokenEstimateQuality::Estimated => TokenEstimateQualityView::Estimated,
    }
}

pub fn map_session_store_error(error: SessionStoreError) -> AgentApiError {
    match error {
        SessionStoreError::SessionAlreadyExists { session_id } => {
            AgentApiError::conflict(format!("session already exists: {session_id}"))
        }
        SessionStoreError::SessionNotFound { session_id } => {
            AgentApiError::not_found(format!("session not found: {session_id}"))
        }
        SessionStoreError::InvalidLimit { limit } => {
            AgentApiError::invalid_request(format!("invalid page limit: {limit}"))
        }
        SessionStoreError::InvalidRetention { .. } => {
            AgentApiError::invalid_request(error.to_string())
        }
        SessionStoreError::InvalidForkPoint { .. } => {
            AgentApiError::invalid_request(error.to_string())
        }
        SessionStoreError::OriginLimitExceeded { .. }
        | SessionStoreError::SubagentAssignmentConflict { .. } => {
            AgentApiError::rejected(error.to_string())
        }
        SessionStoreError::SessionNotClosed { .. } => AgentApiError::rejected(error.to_string()),
        SessionStoreError::ExternalSessionCannotBranch { .. }
        | SessionStoreError::LifecycleControlledSessionCannotBranch { .. } => {
            AgentApiError::rejected(error.to_string())
        }
        SessionStoreError::SessionHasChildren { .. }
        | SessionStoreError::SessionRetentionOwnedBy { .. }
        | SessionStoreError::SessionRetentionNotDue { .. } => {
            AgentApiError::conflict(error.to_string())
        }
        SessionStoreError::SessionTreeNotClosed { .. } => {
            AgentApiError::rejected(error.to_string())
        }
        SessionStoreError::ExpectedHeadMismatch { .. } => {
            AgentApiError::conflict(error.to_string())
        }
        SessionStoreError::MissingBlobs { .. } | SessionStoreError::DataRejected { .. } => {
            AgentApiError::invalid_request(error.to_string())
        }
        SessionStoreError::Store { message } => AgentApiError::internal(message),
    }
}

pub fn map_blob_store_error(error: BlobStoreError) -> AgentApiError {
    match error {
        BlobStoreError::NotFound { blob_ref } => AgentApiError::internal(format!(
            "blob not found while projecting API view: {blob_ref}"
        )),
        BlobStoreError::Store { message } => AgentApiError::internal(message),
    }
}

fn aggregate_api_tool_status(calls: &[ToolCallView]) -> ToolItemStatus {
    if calls.is_empty() {
        return ToolItemStatus::Unavailable;
    }
    // Per-call results commit while siblings run, so one failure does not end a batch.
    if calls.iter().any(|call| {
        matches!(
            call.status,
            ToolItemStatus::Requested | ToolItemStatus::Running
        )
    }) {
        return ToolItemStatus::Running;
    }
    if calls.iter().any(|call| {
        matches!(
            call.status,
            ToolItemStatus::Failed | ToolItemStatus::Unavailable
        )
    }) {
        return ToolItemStatus::Failed;
    }
    if calls
        .iter()
        .all(|call| matches!(call.status, ToolItemStatus::Succeeded))
    {
        return ToolItemStatus::Succeeded;
    }
    if calls
        .iter()
        .any(|call| matches!(call.status, ToolItemStatus::Cancelled))
    {
        return ToolItemStatus::Cancelled;
    }
    ToolItemStatus::Unavailable
}

fn llm_generation_status_to_api(status: &LlmGenerationStatus) -> api::TurnGenerationStatus {
    match status {
        LlmGenerationStatus::Succeeded => api::TurnGenerationStatus::Succeeded,
        LlmGenerationStatus::Failed => api::TurnGenerationStatus::Failed,
        LlmGenerationStatus::Rejected => api::TurnGenerationStatus::Rejected,
        LlmGenerationStatus::Cancelled => api::TurnGenerationStatus::Cancelled,
    }
}

fn tool_effects_for_run(
    projection: &CoreAgentProjection<'_>,
    run_id: RunId,
) -> BTreeMap<String, Vec<ToolEffectView>> {
    let mut effects = BTreeMap::new();
    for entry in projection.entries() {
        let CoreAgentEvent::Tool(ToolEvent::CallCompleted {
            run_id: event_run_id,
            result,
            ..
        }) = &entry.event
        else {
            continue;
        };
        if *event_run_id == run_id && !result.effects.is_empty() {
            effects.insert(
                result.call_id.as_str().to_owned(),
                tool_effects_to_api(&result.effects),
            );
        }
    }
    effects
}

fn tool_effects_to_api(effects: &[harness::ToolEffect]) -> Vec<ToolEffectView> {
    effects
        .iter()
        .filter(|effect| effect.kind != harness::WORKFLOW_TOOL_INVOKE_EFFECT_KIND)
        .map(|effect| ToolEffectView {
            kind: effect.kind.clone(),
            data: effect
                .data
                .clone()
                .into_iter()
                .chain(
                    effect
                        .refs
                        .iter()
                        .map(|(key, blob_ref)| (key.clone(), blob_ref.to_string())),
                )
                .collect(),
        })
        .collect()
}

fn openai_mcp_call_display(value: &Value) -> Option<ProviderContextDisplayView> {
    if value.get("type").and_then(Value::as_str) != Some("mcp_call") {
        return None;
    }

    let name = json_field_text(value, "name")?;
    let server_label = json_field_text(value, "server_label");
    let tool_name = match server_label.as_deref() {
        Some(server_label) if !server_label.is_empty() => format!("{server_label}.{name}"),
        _ => name.clone(),
    };
    let raw_status = value.get("status").and_then(Value::as_str);
    let error = json_field_text(value, "error");
    let is_error = error.is_some() || matches!(raw_status, Some("failed" | "incomplete"));
    let status = match raw_status {
        Some("in_progress" | "running" | "queued") => ToolItemStatus::Running,
        Some("failed" | "incomplete") => ToolItemStatus::Failed,
        _ if is_error => ToolItemStatus::Failed,
        _ => ToolItemStatus::Succeeded,
    };
    let detail = match raw_status {
        Some("completed") | None if !is_error => None,
        Some(status) => Some(status.to_owned()),
        None => Some("failed".to_owned()),
    };

    Some(ProviderContextDisplayView {
        summary: ToolCallDisplayView {
            group: ToolCallDisplayGroup::Mcp,
            verb: server_label
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| "MCP".to_owned()),
            target: Some(name),
            detail,
        },
        tool_name,
        status,
        is_error,
        arguments: json_field_text(value, "arguments"),
        output: json_field_text(value, "output"),
        error,
        duration_ms: None,
    })
}

/// A provider-hosted OpenAI web search shown as a tool step, so a transcript
/// shows the search between the text it interrupts.
fn openai_web_search_call_display(value: &Value) -> Option<ProviderContextDisplayView> {
    if value.get("type").and_then(Value::as_str) != Some("web_search_call") {
        return None;
    }
    let action = value.get("action");
    let target = action
        .and_then(|action| action.get("query").or_else(|| action.get("url")))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let raw_status = value.get("status").and_then(Value::as_str);
    let status = match raw_status {
        Some("in_progress" | "searching" | "queued") => ToolItemStatus::Running,
        Some("failed" | "incomplete") => ToolItemStatus::Failed,
        _ => ToolItemStatus::Succeeded,
    };
    let is_error = status == ToolItemStatus::Failed;
    Some(ProviderContextDisplayView {
        summary: ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: "Search".to_owned(),
            target,
            detail: is_error.then(|| raw_status.unwrap_or("failed").to_owned()),
        },
        tool_name: "web_search".to_owned(),
        status,
        is_error,
        arguments: action.map(Value::to_string),
        output: None,
        error: None,
        duration_ms: None,
    })
}

/// An Anthropic server tool call (`web_search`, `web_fetch`) shown as a tool
/// step. Its result block is a separate entry that stays hidden: the payload
/// is encrypted provider state, and what the model cited is on the message.
fn anthropic_server_tool_use_display(value: &Value) -> Option<ProviderContextDisplayView> {
    if value.get("type").and_then(Value::as_str) != Some("server_tool_use") {
        return None;
    }
    let tool_name = json_field_text(value, "name")?;
    let input = value.get("input");
    let target = input
        .and_then(|input| input.get("query").or_else(|| input.get("url")))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let verb = match tool_name.as_str() {
        "web_search" => "Search",
        "web_fetch" => "Fetch",
        _ => "Run",
    };
    Some(ProviderContextDisplayView {
        summary: ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: verb.to_owned(),
            target,
            detail: None,
        },
        tool_name,
        status: ToolItemStatus::Succeeded,
        is_error: false,
        arguments: input.map(Value::to_string),
        output: None,
        error: None,
        duration_ms: None,
    })
}

fn json_field_text(value: &Value, field: &str) -> Option<String> {
    let text = match value.get(field)? {
        Value::Null => return None,
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).ok()?,
    };
    (!text.is_empty()).then_some(text)
}

fn tool_call_display(
    target: Option<&harness::ResolvedToolTarget>,
    tool_name: &str,
    arguments: &str,
) -> Option<ToolCallDisplayView> {
    let json = serde_json::from_str::<Value>(arguments).ok();
    if let Some(harness::ResolvedToolTarget::Mcp {
        server_label,
        remote_name,
        ..
    }) = target
    {
        return Some(ToolCallDisplayView {
            group: ToolCallDisplayGroup::Mcp,
            verb: server_label.clone(),
            target: Some(remote_name.clone()),
            detail: json.as_ref().and_then(first_scalar_text),
        });
    }
    let normalized = tool_name.to_ascii_lowercase();
    let view = match normalized.as_str() {
        "code_execute" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Code,
            verb: "Run code".to_owned(),
            target: Some("JavaScript".to_owned()),
            detail: json.as_ref().and_then(|json| {
                let Some(code) = json.get("code") else {
                    let script = json.get("ref")?;
                    return first_string(script, &["ref"])
                        .or_else(|| script.as_str().map(str::to_owned));
                };
                let code = code.as_str()?.trim();
                let lines = code.lines().count();
                (lines > 0)
                    .then(|| format!("{lines} {}", if lines == 1 { "line" } else { "lines" }))
            }),
        },
        "blob_info" | "blob_read" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: if normalized == "blob_info" {
                "Inspect blob"
            } else {
                "Read blob"
            }
            .to_owned(),
            target: json.as_ref().and_then(|json| first_string(json, &["ref"])),
            detail: None,
        },
        "blob_put" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Edit,
            verb: "Store blob".to_owned(),
            target: json.as_ref().and_then(|json| first_string(json, &["name"])),
            detail: None,
        },
        "file_reference" | "vfs_reference" | "env_reference" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: "Reference".to_owned(),
            target: json.as_ref().and_then(|json| first_string(json, &["path"])),
            detail: None,
        },
        "read_file" | "read" | "vfs_read_file" | "vfsread" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: "Read".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["path", "file_path"])),
            detail: None,
        },
        "list_dir" | "listdir" | "ls" | "vfs_list_dir" | "vfslistdir" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: "List".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["path"]))
                .or_else(|| Some("/".to_owned())),
            detail: None,
        },
        "grep" | "vfs_grep" | "vfsgrep" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: "Search".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["pattern"])),
            detail: json
                .as_ref()
                .and_then(|json| first_string(json, &["path", "include"]))
                .map(|target| format!("in {target}")),
        },
        "glob" | "vfs_glob" | "vfsglob" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: "Find".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["pattern"])),
            detail: json
                .as_ref()
                .and_then(|json| first_string(json, &["path"]))
                .map(|target| format!("in {target}")),
        },
        "web_fetch" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: "Fetch".to_owned(),
            target: json.as_ref().and_then(|json| first_string(json, &["url"])),
            detail: None,
        },
        "mcp_find_tools" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: json
                .as_ref()
                .and_then(|json| json.get("names"))
                .and_then(Value::as_array)
                .map_or_else(
                    || "Search MCP tools".to_owned(),
                    |_| "Load MCP tool definitions".to_owned(),
                ),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["server"])),
            detail: json.as_ref().and_then(|json| {
                json.get("names")
                    .and_then(Value::as_array)
                    .map(|names| names.iter().filter_map(json_text).collect::<Vec<_>>())
                    .filter(|names| !names.is_empty())
                    .map(|names| names.join(", "))
                    .or_else(|| first_string(json, &["query"]))
            }),
        },
        // Same sentence as a provider-hosted MCP block: the server is the
        // verb, the tool the target, so both paths read alike.
        "mcp_call" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Mcp,
            verb: json
                .as_ref()
                .and_then(|json| first_string(json, &["server"]))
                .unwrap_or_else(|| "MCP".to_owned()),
            target: json.as_ref().and_then(|json| first_string(json, &["tool"])),
            detail: json
                .as_ref()
                .and_then(|json| json.get("arguments"))
                .and_then(first_scalar_text),
        },
        "write_file" | "write" | "vfs_write_file" | "vfswrite" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Edit,
            verb: "Write".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["path", "file_path"])),
            detail: None,
        },
        "edit_file" | "edit" | "vfs_edit_file" | "vfsedit" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Edit,
            verb: "Edit".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["path", "file_path"])),
            detail: None,
        },
        "apply_patch" | "vfs_apply_patch" | "vfsapplypatch" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Edit,
            verb: "Patch".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["patch"]))
                .and_then(|patch| patch_target(&patch)),
            detail: None,
        },
        "exec_command" | "bash" | "run_process" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Execute,
            verb: "Run".to_owned(),
            target: json.as_ref().and_then(command_display),
            detail: json
                .as_ref()
                .and_then(|json| first_string(json, &["cwd", "workdir"]))
                .map(|cwd| format!("in {cwd}")),
        },
        "write_stdin" | "continue_process" | "bashoutput" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Execute,
            verb: "Continue process".to_owned(),
            target: json.as_ref().and_then(|json| {
                first_string(
                    json,
                    &[
                        "promise",
                        "session_id",
                        "handle",
                        "bash_id",
                        "process_id",
                        "id",
                    ],
                )
            }),
            detail: None,
        },
        "killshell" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Execute,
            verb: "Stop process".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["shell_id", "handle", "id"])),
            detail: None,
        },
        // Logs of older sessions still have agent_run, agent_delegate and session_rename.
        "agent_start" | "agent_assign" | "agent_run" | "agent_delegate" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Agent,
            verb: "Delegate".to_owned(),
            target: json.as_ref().and_then(|json| {
                first_string(
                    json,
                    &[
                        "profile",
                        "installed_agent",
                        "session_id",
                        "agent",
                        "child_session_id",
                    ],
                )
            }),
            detail: json.as_ref().and_then(|json| {
                first_string(json, &["label"])
                    .or_else(|| first_string(json, &["input"]).map(|input| summary_line(&input)))
            }),
        },
        "agent_message" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Agent,
            verb: "Message".to_owned(),
            target: json.as_ref().and_then(|json| first_string(json, &["to"])),
            detail: json
                .as_ref()
                .and_then(|json| first_string(json, &["text"]))
                .map(|text| summary_line(&text)),
        },
        "agent_list" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Agent,
            verb: "List agents".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["query"])),
            detail: None,
        },
        "agent_read" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Agent,
            verb: "Read agent".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["session_id"])),
            detail: json
                .as_ref()
                .and_then(|json| first_string(json, &["query", "run"])),
        },
        "agent_configure" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Agent,
            verb: "Configure".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["session_id"])),
            detail: json
                .as_ref()
                .and_then(|json| first_string(json, &["profile"])),
        },
        "universe_list" | "universe_read" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Explore,
            verb: if normalized == "universe_list" {
                "Look up"
            } else {
                "Read"
            }
            .to_owned(),
            target: json.as_ref().and_then(|json| first_string(json, &["kind"])),
            detail: json
                .as_ref()
                .and_then(|json| first_string(json, &["id", "query"])),
        },
        "model_call" => model_call_display(json.as_ref()),
        "agent_rename" | "session_rename" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Agent,
            verb: "Rename session".to_owned(),
            target: json.as_ref().and_then(|json| first_string(json, &["name"])),
            detail: None,
        },
        "agent_close" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Agent,
            verb: "Close".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["session_id", "child_session_id"])),
            detail: None,
        },
        "await" | "cancel" | "detach" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Agent,
            verb: match normalized.as_str() {
                "await" => "Await",
                "cancel" => "Cancel",
                _ => "Detach",
            }
            .to_owned(),
            target: json.as_ref().and_then(|json| string_list(json, "promises")),
            detail: json.as_ref().and_then(|json| {
                let count = json
                    .get("promises")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let any = first_string(json, &["mode"]).is_some_and(|mode| mode == "any");
                match (count, any) {
                    (0 | 1, false) => None,
                    (0 | 1, true) => Some("any".to_owned()),
                    (count, false) => Some(format!("{count} promises")),
                    (count, true) => Some(format!("{count} promises · any")),
                }
            }),
        },
        "bot_emit" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Bot,
            verb: "Emit".to_owned(),
            target: Some(
                match json.as_ref().and_then(|json| first_string(json, &["to"])) {
                    Some(to) => format!("to {to}"),
                    None => "to self".to_owned(),
                },
            ),
            detail: json.as_ref().and_then(|json| {
                let mut parts = first_string(json, &["kind"])
                    .into_iter()
                    .collect::<Vec<_>>();
                if json.get("reply").and_then(Value::as_bool) == Some(true) {
                    parts.push("reply requested".to_owned());
                }
                if let Some(key) = first_string(json, &["sessionKey"]) {
                    parts.push(format!("key {key}"));
                }
                (!parts.is_empty()).then(|| parts.join(" · "))
            }),
        },
        "bot_event_resolve" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Bot,
            verb: "Resolve".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["outcome"])),
            detail: json
                .as_ref()
                .and_then(|json| first_string(json, &["summary"]))
                .map(|summary| summary_line(&summary)),
        },
        "bot_event_read" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Bot,
            verb: "Read event".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["seq"]))
                .map(|seq| format!("#{seq}")),
            detail: json.as_ref().and_then(|json| first_string(json, &["path"])),
        },
        "bot_event_list" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Bot,
            verb: "List events".to_owned(),
            target: None,
            detail: None,
        },
        "bot_status" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Bot,
            verb: "Check status".to_owned(),
            target: None,
            detail: None,
        },
        "bot_trigger_put" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Bot,
            verb: "Set trigger".to_owned(),
            target: json.as_ref().and_then(|json| first_string(json, &["name"])),
            detail: json.as_ref().and_then(|json| first_string(json, &["kind"])),
        },
        "bot_trigger_delete" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Bot,
            verb: "Remove trigger".to_owned(),
            target: json.as_ref().and_then(|json| first_string(json, &["name"])),
            detail: None,
        },
        "bot_trigger_list" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Bot,
            verb: "List triggers".to_owned(),
            target: None,
            detail: None,
        },
        "bot_filter_test" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Bot,
            verb: "Test filter".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["filter"])),
            detail: None,
        },
        "bot_brief_put" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Bot,
            verb: "Update brief".to_owned(),
            target: None,
            detail: json
                .as_ref()
                .and_then(|json| first_string(json, &["brief"]))
                .map(|brief| summary_line(&brief)),
        },
        "sleep" => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Other,
            verb: "Sleep".to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["ms"]))
                .map(|ms| format!("{ms} ms")),
            detail: None,
        },
        _ => ToolCallDisplayView {
            group: ToolCallDisplayGroup::Other,
            verb: tool_name.to_owned(),
            target: json
                .as_ref()
                .and_then(|json| first_string(json, &["path", "file", "command", "cmd"])),
            detail: None,
        },
    };
    Some(view)
}

fn media_kind_for_mime(mime: &str) -> MediaKind {
    let mime = mime.trim().to_ascii_lowercase();
    if mime.starts_with("image/") {
        MediaKind::Image
    } else if mime.starts_with("audio/") {
        MediaKind::Audio
    } else {
        MediaKind::Document
    }
}

fn is_text_message_media_type(media_type: Option<&str>) -> bool {
    match media_type {
        None => true,
        Some(media_type) => {
            let media_type = media_type.trim().to_ascii_lowercase();
            media_type.starts_with("text/")
                || media_type == "application/json"
                || media_type.is_empty()
        }
    }
}

fn first_string(json: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| json_text(json.get(*key)?))
}

fn json_text(value: &Value) -> Option<String> {
    match value {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

/// A call can be shown while its arguments still stream, so any of them may be missing.
fn model_call_display(json: Option<&Value>) -> ToolCallDisplayView {
    let text = |pointer: &str| Some(json?.pointer(pointer)?.as_str()?.to_owned());
    let first_text = || match json?.pointer("/input/content")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => parts
            .iter()
            .find_map(|part| part.as_str().or_else(|| part.get("text")?.as_str()))
            .map(str::to_owned),
        _ => None,
    };
    let (verb, detail) = match text("/operation").as_deref() {
        Some("generate") => ("Ask model", text("/input/instructions").or_else(first_text)),
        Some("decide") => (
            "Decide",
            json.and_then(|json| json.pointer("/input/questions")?.as_object())
                .map(|questions| {
                    let names = questions.keys().map(String::as_str);
                    names.collect::<Vec<_>>().join(", ")
                }),
        ),
        Some("image") => {
            let edits = json
                .and_then(|json| json.pointer("/input/images")?.as_array())
                .is_some_and(|images| !images.is_empty());
            let verb = if edits { "Edit image" } else { "Make image" };
            (verb, text("/input/prompt"))
        }
        Some("transcribe") => {
            let reference = text("/input/audio/ref").or_else(|| text("/input/audio"));
            let name = reference
                .and_then(|reference| harness::content_refs::WrittenRef::parse(&reference)?.label);
            ("Transcribe", text("/input/audio/name").or(name))
        }
        _ => ("Ask model", None),
    };
    ToolCallDisplayView {
        group: ToolCallDisplayGroup::Other,
        verb: verb.to_owned(),
        // Without the provider and its API. The name of a model can have slashes itself.
        target: text("/model").map(|id| match id.splitn(3, '/').nth(2) {
            Some(model) => model.to_owned(),
            None => id,
        }),
        detail: detail
            .map(|detail| summary_line(&detail))
            .filter(|detail| !detail.is_empty()),
    }
}

/// The first non-empty line of a longer text, cut to a readable width so it
/// fits a one-line activity row.
fn summary_line(text: &str) -> String {
    const MAX_CHARS: usize = 80;
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if line.chars().count() <= MAX_CHARS {
        return line.to_owned();
    }
    let mut cut: String = line.chars().take(MAX_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// Comma-joined string items of an array field.
fn string_list(json: &Value, key: &str) -> Option<String> {
    let items = json
        .get(key)?
        .as_array()?
        .iter()
        .filter_map(json_text)
        .collect::<Vec<_>>();
    (!items.is_empty()).then(|| items.join(", "))
}

/// The first scalar value inside an object, as a short hint of what a
/// generic call was about (an id, a query, a path).
fn first_scalar_text(value: &Value) -> Option<String> {
    value.as_object()?.values().find_map(|value| match value {
        Value::String(text) if !text.trim().is_empty() => Some(summary_line(text)),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    })
}

fn command_display(json: &Value) -> Option<String> {
    if let Some(command) = first_string(json, &["command", "cmd"]) {
        return Some(command);
    }
    let argv = json.get("argv")?.as_array()?;
    let parts = argv.iter().filter_map(json_text).collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn patch_target(patch: &str) -> Option<String> {
    patch.lines().find_map(|line| {
        line.strip_prefix("*** Add File: ")
            .or_else(|| line.strip_prefix("*** Update File: "))
            .or_else(|| line.strip_prefix("*** Delete File: "))
            .or_else(|| line.strip_prefix("*** Move to: "))
            .map(str::to_owned)
    })
}

/// Map each superseded catalog version to the newer entry that updated it.
fn superseded_by_map(entries: &[&ContextEntry]) -> BTreeMap<ContextEntryId, ContextEntryId> {
    entries
        .iter()
        .filter_map(|entry| entry.supersedes.map(|older| (older, entry.entry_id)))
        .collect()
}

/// Project provider usage. Every adapter already reports `input_tokens` as
/// the whole prompt (the Anthropic adapter folds its separately reported
/// cache read/write counts in and keeps the uncached count in
/// `cache_miss_input_tokens`), so this is a field copy.
fn llm_usage_to_api(usage: &harness::LlmUsage) -> LlmUsageView {
    LlmUsageView {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        total_tokens: usage.total_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        cache_write_input_tokens: usage.cache_write_input_tokens,
    }
}

/// Convert the store display projection without reading payload blobs. The profile that the
/// session uses is not in it, so the caller adds that.
pub fn session_summary_details(
    summary: &harness::storage::summary::SessionSummary,
) -> api::SessionSummaryDetails {
    use harness::storage::summary::LastRunStatus;
    api::SessionSummaryDetails {
        external_agent_id: summary.external_agent_id.clone(),
        activity_phase: summary.activity_phase.clone(),
        activity_since_ms: summary.activity_since_ms,
        last_run: summary
            .last_run
            .as_ref()
            .map(|run| api::SessionLastRunView {
                run_id: api_run_id(run.run_id),
                status: match run.status {
                    LastRunStatus::Completed => ApiRunStatus::Completed,
                    LastRunStatus::Failed | LastRunStatus::Interrupted => ApiRunStatus::Failed,
                    LastRunStatus::Cancelled => ApiRunStatus::Cancelled,
                },
                failure_kind: if run.status == LastRunStatus::Interrupted {
                    Some(RunFailureKindView::AgentInterrupted)
                } else {
                    run.failure_kind.clone().map(run_failure_kind_to_api)
                },
                finished_at_ms: run.finished_at_ms,
            }),
        execution_failure: summary.execution_failure.map(|failure| match failure {
            harness::storage::summary::ExecutionFailure::Failed => {
                api::SessionExecutionFailureView::Failed
            }
            harness::storage::summary::ExecutionFailure::Terminated => {
                api::SessionExecutionFailureView::Terminated
            }
            harness::storage::summary::ExecutionFailure::TimedOut => {
                api::SessionExecutionFailureView::TimedOut
            }
            harness::storage::summary::ExecutionFailure::Missing => {
                api::SessionExecutionFailureView::Missing
            }
        }),
        last_message_preview: summary.last_message_preview.clone(),
        last_message_role: summary
            .last_message_role
            .as_ref()
            .map(context_message_role_to_api),
        last_message_at_ms: summary.last_message_at_ms,
        last_message_origin: summary.last_message_origin.clone(),
        environment_id: summary.environment_id.clone(),
        profile: None,
        attachments: api::SessionAttachmentsView {
            workspaces: summary.attachments.workspaces.clone(),
            environments: summary.attachments.environments.clone(),
            mcp_servers: summary.attachments.mcp_servers.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use harness::{
        BlobRef, ContextEntryId, CoreAgentJoins, EventSeq, SessionPosition, TokenEstimate,
        TokenEstimateQuality,
        storage::{BlobStore, InMemoryBlobStore},
    };

    use serde_json::json;

    use super::*;

    /// The harness keeps its own mirror of the public attribution. Each
    /// variant must project to its public counterpart and to the same JSON.
    #[test]
    fn recorded_attributions_project_to_the_public_shape() {
        assert_eq!(attribution(None), None);
        for (recorded, public) in [
            (
                harness::Attribution::Actor {
                    id: "user-1".into(),
                },
                api::Attribution::Actor {
                    id: "user-1".into(),
                },
            ),
            (
                harness::Attribution::Token {
                    name: "ci-bot".into(),
                },
                api::Attribution::Token {
                    name: "ci-bot".into(),
                },
            ),
            (
                harness::Attribution::Token {
                    name: "platform".into(),
                },
                api::Attribution::Token {
                    name: "platform".into(),
                },
            ),
            (harness::Attribution::Local, api::Attribution::Local),
            (
                harness::Attribution::Internal {
                    component: "controller".into(),
                    cause: "bot".into(),
                },
                api::Attribution::Internal {
                    component: "controller".into(),
                    cause: "bot".into(),
                },
            ),
            (
                harness::Attribution::Session {
                    session_id: "parent".into(),
                    run_id: "run_1".into(),
                },
                api::Attribution::Session {
                    session_id: "parent".into(),
                    run_id: "run_1".into(),
                },
            ),
        ] {
            assert_eq!(attribution(Some(&recorded)), Some(public.clone()));
            assert_eq!(
                serde_json::to_value(&recorded).unwrap(),
                serde_json::to_value(&public).unwrap()
            );
        }
    }

    #[test]
    fn compaction_projection_preserves_requested_policy_and_reports_signed_transition() {
        let mut state = CoreAgentState::new();
        state.lifecycle.config = Some(SessionConfig {
            options: harness::ModelOptions {
                compaction: Some(CompactionPolicy::ProviderTriggered {
                    compact_threshold_tokens: None,
                }),
                input_limit_tokens: Some(100_000),
                ..Default::default()
            },
            ..SessionConfig::new(ModelSelection {
                provider_id: "anthropic".into(),
                api_kind: ProviderApiKind::AnthropicMessages,
                model: "claude-opus-5-5".into(),
            })
        });
        let view = context_compaction_to_api(&state).unwrap();
        assert_eq!(
            view.threshold_source,
            api::ContextCompactionThresholdSource::ProviderDefault
        );
        let mut retained = context_entry(
            1,
            ContextEntrySource::Runtime {
                label: harness::STANDALONE_COMPACTION_SOURCE.into(),
            },
        );
        retained.content.provider_kind =
            Some(harness::ANTHROPIC_MESSAGES_COMPACTION_PROVIDER_KIND.into());
        state.context.entries.push(retained);
        assert_eq!(
            context_compaction_to_api(&state).unwrap().effective_mode,
            api::ContextCompactionMode::ProviderTriggered,
            "plain summaries do not force a native transition"
        );
        state.context.entries[0].kind = ContextEntryKind::ProviderOpaque;
        let view = context_compaction_to_api(&state).unwrap();
        assert_eq!(
            view.requested_mode,
            api::ContextCompactionMode::ProviderTriggered
        );
        assert_eq!(
            view.effective_mode,
            api::ContextCompactionMode::ProviderStandalone
        );
        assert_eq!(view.compact_threshold_tokens, Some(80_000));
        assert_eq!(
            view.threshold_source,
            api::ContextCompactionThresholdSource::InputCapacity
        );
        state.lifecycle.config.as_mut().unwrap().options.compaction =
            Some(CompactionPolicy::Disabled);
        let view = context_compaction_to_api(&state).unwrap();
        assert_eq!(view.effective_mode, api::ContextCompactionMode::Disabled);
        assert_eq!(view.compact_threshold_tokens, None);
    }

    fn responses_config(compaction: Option<CompactionPolicy>) -> SessionConfig {
        SessionConfig {
            options: harness::ModelOptions {
                compaction,
                ..Default::default()
            },
            ..SessionConfig::new(ModelSelection {
                provider_id: "openai".into(),
                api_kind: ProviderApiKind::OpenAiResponses,
                model: "gpt-test".into(),
            })
        }
    }

    fn triggered_default(threshold: u32) -> harness::ModelSettingDefaults {
        harness::ModelSettingDefaults {
            compaction: Some(CompactionPolicy::ProviderTriggered {
                compact_threshold_tokens: Some(threshold),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn compaction_view_reports_where_its_mode_came_from() {
        use api::{ContextCompactionMode as Mode, ContextCompactionModeSource as ModeSource};
        let mut state = CoreAgentState::new();
        state.lifecycle.config = Some(responses_config(None));
        let view = context_compaction_to_api(&state).unwrap();
        assert_eq!(view.mode_source, ModeSource::Engine);
        assert_eq!(
            view.requested_mode,
            Mode::ProviderStandalone,
            "never disabled"
        );

        // Idle: the last generation's model default.
        state.context.last_generation = Some(harness::ContextGenerationMetadata {
            model: state.lifecycle.config.as_ref().unwrap().model.clone(),
            input_limit_tokens: None,
            input_types: None,
            model_defaults: triggered_default(60_000),
        });
        let view = context_compaction_to_api(&state).unwrap();
        assert_eq!(view.mode_source, ModeSource::Model);
        assert_eq!(view.requested_mode, Mode::ProviderTriggered);
        assert_eq!(view.compact_threshold_tokens, Some(60_000));
        assert_eq!(
            view.threshold_source,
            api::ContextCompactionThresholdSource::Override
        );

        // A run in flight: its own recorded default.
        let (mut active, _) = state_with_mcp_approval();
        active.lifecycle.config = state.lifecycle.config.clone();
        active.context.last_generation = state.context.last_generation.clone();
        active
            .runs
            .active
            .as_mut()
            .unwrap()
            .model_facts
            .model_defaults = triggered_default(70_000);
        let view = context_compaction_to_api(&active).unwrap();
        assert_eq!(view.mode_source, ModeSource::Model);
        assert_eq!(view.compact_threshold_tokens, Some(70_000));

        // The session's own policy wins over both.
        active.lifecycle.config.as_mut().unwrap().options.compaction =
            Some(CompactionPolicy::Disabled);
        let view = context_compaction_to_api(&active).unwrap();
        assert_eq!(view.mode_source, ModeSource::Session);
        assert_eq!(view.requested_mode, Mode::Disabled);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_view_reports_the_facts_recorded_at_acceptance() {
        let blobs = InMemoryBlobStore::new();
        let run_id = RunId::new(1);
        let source = RunSource::Input { input: Vec::new() };
        let accepted = |model_facts: harness::RunModelFacts| {
            [CoreAgentEntry {
                position: SessionPosition {
                    seq: EventSeq::new(1),
                },
                observed_at_ms: 1,
                joins: CoreAgentJoins::default(),
                event: CoreAgentEvent::Run(harness::RunEvent::Accepted(
                    harness::AcceptedRunEvent {
                        run_id,
                        submission_id: None,
                        source: source.clone(),
                        run_config: Default::default(),
                        model_facts,
                        prepare_at_start: false,
                        config_revision: 0,
                        notify_on_terminal: Vec::new(),
                        requested_by: None,
                    },
                )),
            }]
        };
        let project = |state: CoreAgentState, entries: Vec<CoreAgentEntry>| {
            let blobs = &blobs;
            let source = &source;
            async move {
                CoreAgentProjector::new(blobs)
                    .project_run_with_metadata(ProjectRun {
                        state: &state,
                        entries: &entries,
                        run_id,
                        status: ApiRunStatus::Completed,
                        output: None,
                        source,
                        started_at_ms: Some(1),
                        finished_at_ms: Some(2),
                        usage: None,
                        failure: None,
                        earlier_events_omitted: false,
                    })
                    .await
                    .expect("project run")
                    .model_facts
            }
        };
        let recorded = harness::RunModelFacts {
            input_limit_tokens: Some(100_000),
            input_types: Some(
                [harness::ModelInputType::Pdf, harness::ModelInputType::Text]
                    .into_iter()
                    .collect(),
            ),
            model_defaults: harness::ModelSettingDefaults {
                reasoning_effort: Some("low".into()),
                max_output_tokens: Some(4_096),
                compaction: Some(CompactionPolicy::Disabled),
            },
        };
        let expected = api::RunModelFactsView {
            input_limit_tokens: Some(100_000),
            input_types: Some(vec![api::ModelInputType::Text, api::ModelInputType::Pdf]),
            defaults: api::ModelSettingDefaultsView {
                reasoning_effort: Some("low".into()),
                max_output_tokens: Some(4_096),
                compaction: Some(api::CompactionPolicy::Disabled),
            },
        };

        // Finished or pruned: the accepted event in the run's page.
        assert_eq!(
            project(CoreAgentState::new(), accepted(recorded.clone()).to_vec()).await,
            Some(expected.clone())
        );
        // Prepared at its start: that event has them, and the accepted one none.
        let mut entries = accepted(Default::default()).to_vec();
        entries.push(CoreAgentEntry {
            event: CoreAgentEvent::Run(harness::RunEvent::Prepared {
                run_id,
                input: Vec::new(),
                model_facts: recorded.clone(),
            }),
            ..entries[0].clone()
        });
        assert_eq!(
            project(CoreAgentState::new(), entries).await,
            Some(expected.clone())
        );
        // Active: state holds the facts, whatever the page shows.
        let (mut active, _) = state_with_mcp_approval();
        let run = active.runs.active.as_mut().unwrap();
        run.interactions.clear();
        run.model_facts = recorded;
        assert_eq!(project(active, Vec::new()).await, Some(expected));

        // Recorded before other facts were kept: only the limit.
        let only_limit = harness::RunModelFacts {
            input_limit_tokens: Some(200_000),
            ..Default::default()
        };
        assert_eq!(
            project(CoreAgentState::new(), accepted(only_limit).to_vec()).await,
            Some(api::RunModelFactsView {
                input_limit_tokens: Some(200_000),
                ..Default::default()
            })
        );
        // Nothing recorded.
        assert_eq!(
            project(CoreAgentState::new(), accepted(Default::default()).to_vec()).await,
            None
        );
        assert_eq!(project(CoreAgentState::new(), Vec::new()).await, None);
    }

    fn tool_call_with_status(status: ToolItemStatus) -> ToolCallView {
        ToolCallView {
            tool_id: None,
            call_id: "call-1".to_owned(),
            tool_name: "read_file".to_owned(),
            arguments_ref: "sha256:args".to_owned(),
            arguments: None,
            arguments_preview_truncated: false,
            output: None,
            output_ref: None,
            output_preview_truncated: false,
            output_bytes: None,
            truncated: false,
            is_error: false,
            status,
            effects: Vec::new(),
            display: None,
            started_at_ms: None,
            finished_at_ms: None,
            duration_ms: None,
            media: Vec::new(),
        }
    }

    #[test]
    fn code_display_summarizes_source_without_exposing_it_in_the_row() {
        let display = tool_call_display(None, "code_execute", r#"{"code":"const result = await tools.vfs_read_file({path:'/notes'});\ntext(result);\n"}"#).unwrap();
        assert_eq!(display.group, ToolCallDisplayGroup::Code);
        assert_eq!(display.verb, "Run code");
        assert_eq!(display.target.as_deref(), Some("JavaScript"));
        assert_eq!(display.detail.as_deref(), Some("2 lines"));
        assert_eq!(
            tool_call_display(None, "code_execute", r#"{"code":"return 1"}"#)
                .unwrap()
                .detail
                .as_deref(),
            Some("1 line")
        );
        for arguments in [
            r#"{"ref":"ref:3f9a2c1d4e7b5a60/script.js","args":{"n":1}}"#,
            r#"{"ref":{"ref":"ref:3f9a2c1d4e7b5a60/script.js"}}"#,
        ] {
            let display = tool_call_display(None, "code_execute", arguments).unwrap();
            assert_eq!(
                display.detail.as_deref(),
                Some("ref:3f9a2c1d4e7b5a60/script.js")
            );
        }
        for arguments in ["{", "{}", r#"{"code":" "}"#] {
            let display = tool_call_display(None, "code_execute", arguments).unwrap();
            assert_eq!(display.group, ToolCallDisplayGroup::Code);
            assert_eq!(display.detail, None);
        }
    }

    #[test]
    fn filesystem_surfaces_share_activity_styles() {
        for (names, group, verb, args, target) in [
            (
                vec!["read_file", "Read", "vfs_read_file", "VfsRead"],
                ToolCallDisplayGroup::Explore,
                "Read",
                r#"{"path":"/notes"}"#,
                "/notes",
            ),
            (
                vec!["list_dir", "ListDir", "vfs_list_dir", "VfsListDir"],
                ToolCallDisplayGroup::Explore,
                "List",
                r#"{"path":"/docs"}"#,
                "/docs",
            ),
            (
                vec!["grep", "Grep", "vfs_grep", "VfsGrep"],
                ToolCallDisplayGroup::Explore,
                "Search",
                r#"{"pattern":"todo"}"#,
                "todo",
            ),
            (
                vec!["glob", "Glob", "vfs_glob", "VfsGlob"],
                ToolCallDisplayGroup::Explore,
                "Find",
                r#"{"pattern":"*.rs"}"#,
                "*.rs",
            ),
            (
                vec!["write_file", "Write", "vfs_write_file", "VfsWrite"],
                ToolCallDisplayGroup::Edit,
                "Write",
                r#"{"path":"/notes"}"#,
                "/notes",
            ),
            (
                vec!["edit_file", "Edit", "vfs_edit_file", "VfsEdit"],
                ToolCallDisplayGroup::Edit,
                "Edit",
                r#"{"path":"/notes"}"#,
                "/notes",
            ),
            (
                vec!["apply_patch", "vfs_apply_patch", "VfsApplyPatch"],
                ToolCallDisplayGroup::Edit,
                "Patch",
                r#"{"patch":"*** Begin Patch\n*** Update File: /notes\n*** End Patch"}"#,
                "/notes",
            ),
        ] {
            for name in names {
                let display = tool_call_display(None, name, args).unwrap();
                assert_eq!(display.group, group, "{name}");
                assert_eq!(display.verb, verb, "{name}");
                assert_eq!(display.target.as_deref(), Some(target), "{name}");
            }
        }
    }

    #[test]
    fn storage_and_background_commands_have_specific_activity_rows() {
        for (name, args, group, verb, target) in [
            (
                "blob_info",
                r#"{"ref":"ref:abc"}"#,
                ToolCallDisplayGroup::Explore,
                "Inspect blob",
                "ref:abc",
            ),
            (
                "blob_read",
                r#"{"ref":"sha256:abc"}"#,
                ToolCallDisplayGroup::Explore,
                "Read blob",
                "sha256:abc",
            ),
            (
                "blob_put",
                r#"{"name":"report.txt","text":"private content"}"#,
                ToolCallDisplayGroup::Edit,
                "Store blob",
                "report.txt",
            ),
            (
                "vfs_reference",
                r#"{"path":"/report.txt"}"#,
                ToolCallDisplayGroup::Explore,
                "Reference",
                "/report.txt",
            ),
            (
                "file_reference",
                r#"{"path":"/report.txt"}"#,
                ToolCallDisplayGroup::Explore,
                "Reference",
                "/report.txt",
            ),
            // Recorded before the tool was renamed.
            (
                "env_reference",
                r#"{"path":"/report.txt"}"#,
                ToolCallDisplayGroup::Explore,
                "Reference",
                "/report.txt",
            ),
            (
                "BashOutput",
                r#"{"bash_id":"promise_7"}"#,
                ToolCallDisplayGroup::Execute,
                "Continue process",
                "promise_7",
            ),
            (
                "write_stdin",
                r#"{"promise":"promise_7","chars":"y\n"}"#,
                ToolCallDisplayGroup::Execute,
                "Continue process",
                "promise_7",
            ),
            // Recorded before the argument was renamed.
            (
                "write_stdin",
                r#"{"session_id":"promise_7"}"#,
                ToolCallDisplayGroup::Execute,
                "Continue process",
                "promise_7",
            ),
            (
                "KillShell",
                r#"{"shell_id":"promise_7"}"#,
                ToolCallDisplayGroup::Execute,
                "Stop process",
                "promise_7",
            ),
        ] {
            let display = tool_call_display(None, name, args).unwrap();
            assert_eq!(display.group, group, "{name}");
            assert_eq!(display.verb, verb, "{name}");
            assert_eq!(display.target.as_deref(), Some(target), "{name}");
        }
    }

    #[test]
    fn injected_mcp_display_preserves_names_and_unknown_tools_stay_generic() {
        let binding = harness::ResolvedToolTarget::Mcp {
            server_tool_id: harness::ToolId::new("mcp_docs__internal"),
            server_label: "docs__internal".into(),
            remote_name: "search_by_document_metadata".into(),
        };
        let display = tool_call_display(
            Some(&binding),
            "mcp_docs__search_hash_metadata",
            r#"{"query":"QuickJS"}"#,
        )
        .unwrap();
        assert_eq!(display.group, ToolCallDisplayGroup::Mcp);
        assert_eq!(display.verb, "docs__internal");
        assert_eq!(
            display.target.as_deref(),
            Some("search_by_document_metadata")
        );
        assert_eq!(display.detail.as_deref(), Some("QuickJS"));
        for name in [
            "mcp_docs__Search",
            "custom_tool",
            "mcp_unknown",
            "mcp___",
            "mcp_docs__",
        ] {
            let display = tool_call_display(None, name, "{}").unwrap();
            assert_eq!(display.group, ToolCallDisplayGroup::Other);
            assert_eq!(display.verb, name);
        }
    }

    #[test]
    fn runtime_mcp_search_call_displays_the_resolved_server_and_tool() {
        let display = tool_call_display(
            None,
            "mcp_call",
            r#"{"server":"configurator","tool":"lightspeed_models_list","arguments":{}}"#,
        )
        .expect("display");
        assert_eq!(display.group, ToolCallDisplayGroup::Mcp);
        assert_eq!(display.verb, "configurator");
        assert_eq!(display.target.as_deref(), Some("lightspeed_models_list"));
        assert_eq!(display.detail, None);

        let display = tool_call_display(
            None,
            "mcp_call",
            r#"{"server":"stripe","tool":"retrieve_subscription","arguments":{"id":"sub_1R0aB3"}}"#,
        )
        .expect("display");
        assert_eq!(display.detail.as_deref(), Some("sub_1R0aB3"));
    }

    #[test]
    fn provider_hosted_mcp_call_reads_like_the_builtin_bridge() {
        let display = openai_mcp_call_display(&serde_json::json!({
            "type": "mcp_call",
            "name": "retrieve_subscription",
            "server_label": "stripe",
            "status": "completed",
        }))
        .expect("display");
        assert_eq!(display.summary.group, ToolCallDisplayGroup::Mcp);
        assert_eq!(display.summary.verb, "stripe");
        assert_eq!(
            display.summary.target.as_deref(),
            Some("retrieve_subscription")
        );
        assert_eq!(display.tool_name, "stripe.retrieve_subscription");
    }

    #[test]
    fn subagent_calls_display_the_profile_and_the_brief() {
        let display = tool_call_display(
            None,
            "agent_start",
            r#"{"profile":"reviewer","input":"Review the diff on skills2.\n\nFocus on tests."}"#,
        )
        .expect("display");
        assert_eq!(display.group, ToolCallDisplayGroup::Agent);
        assert_eq!(display.verb, "Delegate");
        assert_eq!(display.target.as_deref(), Some("reviewer"));
        assert_eq!(
            display.detail.as_deref(),
            Some("Review the diff on skills2.")
        );

        let display = tool_call_display(
            None,
            "agent_assign",
            r#"{"session_id":"reviewer-child","input":"Check the updated diff"}"#,
        )
        .expect("display");
        assert_eq!(display.group, ToolCallDisplayGroup::Agent);
        assert_eq!(display.verb, "Delegate");
        assert_eq!(display.target.as_deref(), Some("reviewer-child"));

        let display = tool_call_display(
            None,
            "agent_delegate",
            r#"{"agent":"researcher","input":"Find prior art","label":"Prior art"}"#,
        )
        .expect("display");
        assert_eq!(display.detail.as_deref(), Some("Prior art"));

        let display = tool_call_display(
            None,
            "agent_message",
            r#"{"to":"parent","text":"Found the issue.\nI will send a patch."}"#,
        )
        .expect("display");
        assert_eq!(display.group, ToolCallDisplayGroup::Agent);
        assert_eq!(display.verb, "Message");
        assert_eq!(display.target.as_deref(), Some("parent"));
        assert_eq!(display.detail.as_deref(), Some("Found the issue."));

        let display = tool_call_display(None, "agent_close", r#"{"session_id":"reviewer-child"}"#)
            .expect("display");
        assert_eq!(display.group, ToolCallDisplayGroup::Agent);
        assert_eq!(display.verb, "Close");
        assert_eq!(display.target.as_deref(), Some("reviewer-child"));

        let display = tool_call_display(
            None,
            "await",
            r#"{"promises":["promise_3","promise_4"],"mode":"any"}"#,
        )
        .expect("display");
        assert_eq!(display.group, ToolCallDisplayGroup::Agent);
        assert_eq!(display.verb, "Await");
        assert_eq!(display.target.as_deref(), Some("promise_3, promise_4"));
        assert_eq!(display.detail.as_deref(), Some("2 promises · any"));
    }

    #[test]
    fn bot_emit_distinguishes_self_from_addressed_peers() {
        let display = tool_call_display(
            None,
            "bot_emit",
            r#"{"kind":"bug.confirmed","summary":"Duplicates on page boundary","to":"escalations","reply":true}"#,
        )
        .expect("display");
        assert_eq!(display.group, ToolCallDisplayGroup::Bot);
        assert_eq!(display.verb, "Emit");
        assert_eq!(display.target.as_deref(), Some("to escalations"));
        assert_eq!(
            display.detail.as_deref(),
            Some("bug.confirmed · reply requested")
        );

        let display = tool_call_display(
            None,
            "bot_emit",
            r#"{"kind":"research.followup","summary":"Nightly","sessionKey":"nightly"}"#,
        )
        .expect("display");
        assert_eq!(display.target.as_deref(), Some("to self"));
        assert_eq!(
            display.detail.as_deref(),
            Some("research.followup · key nightly")
        );
    }

    #[test]
    fn model_calls_show_what_is_asked_of_which_model() {
        let shown = |arguments: Value| {
            let display = tool_call_display(None, "model_call", &arguments.to_string()).unwrap();
            assert_eq!(display.group, ToolCallDisplayGroup::Other);
            (
                display.verb,
                display.target.unwrap_or_default(),
                display.detail.unwrap_or_default(),
            )
        };
        let image = "openai/openai:images/gpt-image-2";
        let file = json!({ "ref": "ref:0123456789abcdef/note.ogg" });
        for (arguments, verb, target, detail) in [
            (
                json!({ "model": "openrouter/openrouter:decisions/typesafe/jev-1.16", "operation": "decide",
                    "input": { "content": "x", "questions": { "next": {}, "urgent": {} } } }),
                "Decide",
                "typesafe/jev-1.16",
                "next, urgent",
            ),
            (
                json!({ "model": "router", "operation": "generate",
                    "input": { "instructions": "Extract it.\nThen stop.", "content": "Invoice" } }),
                "Ask model",
                "router",
                "Extract it.",
            ),
            (
                json!({ "operation": "generate", "input": { "content": [file, { "text": "Compare" }] } }),
                "Ask model",
                "",
                "Compare",
            ),
            (
                json!({ "model": image, "operation": "image", "input": { "prompt": "A fox", "images": [] } }),
                "Make image",
                "gpt-image-2",
                "A fox",
            ),
            (
                json!({ "model": image, "operation": "image", "input": { "prompt": "A forest", "images": [file] } }),
                "Edit image",
                "gpt-image-2",
                "A forest",
            ),
            (
                json!({ "model": "a/b", "operation": "transcribe", "input": { "audio": file } }),
                "Transcribe",
                "a/b",
                "note.ogg",
            ),
            (json!({}), "Ask model", "", ""),
            (json!({ "operation": "decide" }), "Decide", "", ""),
            (
                json!({ "operation": "image", "input": 3 }),
                "Make image",
                "",
                "",
            ),
        ] {
            let expected = (verb.to_owned(), target.to_owned(), detail.to_owned());
            assert_eq!(shown(arguments), expected);
        }
        let partial = tool_call_display(None, "model_call", r#"{"model":"op"#).unwrap();
        assert_eq!(partial.verb, "Ask model");
    }

    #[test]
    fn summary_line_takes_the_first_line_and_cuts_on_a_char_boundary() {
        assert_eq!(summary_line("\n  first 🦀 line \nsecond"), "first 🦀 line");
        let long = "é".repeat(100);
        let cut = summary_line(&long);
        assert_eq!(cut.chars().count(), 80);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn runtime_mcp_detail_display_names_the_requested_tools() {
        let display = tool_call_display(
            None,
            "mcp_find_tools",
            r#"{"server":"configurator","names":["models_list","sessions_read"]}"#,
        )
        .expect("display");
        assert_eq!(display.verb, "Load MCP tool definitions");
        assert_eq!(display.target.as_deref(), Some("configurator"));
        assert_eq!(
            display.detail.as_deref(),
            Some("models_list, sessions_read")
        );
    }

    #[test]
    fn cancelled_tool_status_is_preserved_and_aggregated_neutrally() {
        assert_eq!(
            core_tool_status_to_api_status(ToolCallStatus::Cancelled),
            ToolItemStatus::Cancelled
        );
        assert_eq!(
            aggregate_api_tool_status(&[
                tool_call_with_status(ToolItemStatus::Succeeded),
                tool_call_with_status(ToolItemStatus::Cancelled),
            ]),
            ToolItemStatus::Cancelled
        );
        assert_eq!(
            aggregate_api_tool_status(&[
                tool_call_with_status(ToolItemStatus::Cancelled),
                tool_call_with_status(ToolItemStatus::Running),
            ]),
            ToolItemStatus::Running
        );
        assert_eq!(
            aggregate_api_tool_status(&[
                tool_call_with_status(ToolItemStatus::Cancelled),
                tool_call_with_status(ToolItemStatus::Failed),
            ]),
            ToolItemStatus::Failed
        );
        // A failed call does not end a batch whose siblings are still going.
        assert_eq!(
            aggregate_api_tool_status(&[
                tool_call_with_status(ToolItemStatus::Failed),
                tool_call_with_status(ToolItemStatus::Running),
            ]),
            ToolItemStatus::Running
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn steering_events_expose_the_submission_join_for_client_reconciliation() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let entry = CoreAgentEntry {
            position: SessionPosition {
                seq: EventSeq::new(1),
            },
            observed_at_ms: 1,
            joins: CoreAgentJoins {
                run_id: Some(RunId::new(2)),
                ..Default::default()
            },
            event: CoreAgentEvent::Run(RunEvent::SteeringAccepted {
                run_id: RunId::new(2),
                steering_id: harness::SteeringId::new(3),
                submission_id: harness::SubmissionId::new("local-steer"),
                input: vec![],
                requested_by: None,
            }),
        };
        let projected = projector
            .project_entry(&SessionId::new("session"), &entry)
            .await
            .unwrap();
        assert_eq!(
            projected.joins.submission_id.as_deref(),
            Some("local-steer")
        );
        assert_eq!(projected.joins.run_id.as_deref(), Some("run_2"));
        assert!(
            matches!(projected.kind, SessionEventKindView::RunSteeringAccepted { steering_id, .. } if steering_id == "steering_3")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn each_call_of_a_batch_shows_how_far_it_got() {
        let blobs = InMemoryBlobStore::new();
        let long = "x".repeat(MAX_INLINE_TEXT_BYTES + 1);
        let arguments_ref = blobs.insert_text(&long).await;
        let output_ref = blobs.insert_text(&long).await;
        let run_id = RunId::new(1);
        let turn_id = harness::TurnId::new(1);
        let batch_id = harness::ToolBatchId::new(1);
        let call = |id: &str, tool_id: Option<&str>| harness::ObservedToolCall {
            call_id: harness::ToolCallId::new(id),
            target: tool_id.map(harness::ToolId::new).map(Into::into),
            tool_name: harness::ToolName::new("read_file"),
            provider_kind: None,
            arguments_ref: arguments_ref.clone(),
            native_call_ref: None,
        };
        let event = |seq: u64, event: CoreAgentEvent| CoreAgentEntry {
            position: SessionPosition {
                seq: EventSeq::new(seq),
            },
            observed_at_ms: seq,
            joins: CoreAgentJoins::default(),
            event,
        };
        let entries = [
            event(
                1,
                CoreAgentEvent::Tool(ToolEvent::BatchStarted {
                    run_id,
                    turn_id,
                    batch_id,
                    toolset_revision: 0,
                    calls: vec![
                        call("waiting", Some("read_file")),
                        call("started", Some("read_file")),
                        call("no_such_tool", None),
                        call("finished", Some("read_file")),
                    ],
                }),
            ),
            event(
                2,
                CoreAgentEvent::Tool(ToolEvent::CallStarted {
                    run_id,
                    turn_id,
                    batch_id,
                    call_id: harness::ToolCallId::new("started"),
                    tool_name: harness::ToolName::new("read_file"),
                    arguments_ref: arguments_ref.clone(),
                }),
            ),
            event(
                3,
                CoreAgentEvent::Tool(ToolEvent::CallStarted {
                    run_id,
                    turn_id,
                    batch_id,
                    call_id: harness::ToolCallId::new("finished"),
                    tool_name: harness::ToolName::new("read_file"),
                    arguments_ref: arguments_ref.clone(),
                }),
            ),
            event(
                4,
                CoreAgentEvent::Context(ContextEvent::EntriesApplied {
                    retain_catalog_history: false,
                    base_revision: 0,
                    entries: vec![ContextEntry {
                        kind: ContextEntryKind::ToolResult {
                            call_id: harness::ToolCallId::new("finished"),
                            is_error: true,
                        },
                        content: harness::ContentRef {
                            content_ref: output_ref.clone(),
                            media_type: None,
                            provider_kind: None,
                        },
                        ..context_entry(
                            1,
                            ContextEntrySource::Tool {
                                run_id,
                                turn_id,
                                batch_id: Some(batch_id),
                            },
                        )
                    }],
                }),
            ),
            event(
                5,
                CoreAgentEvent::Tool(ToolEvent::CallCompleted {
                    run_id,
                    turn_id,
                    batch_id,
                    result: harness::ToolCallResult {
                        call_id: harness::ToolCallId::new("finished"),
                        status: ToolCallStatus::Failed,
                        output_ref: None,
                        model_visible_context_entries: Vec::new(),
                        error_ref: None,
                        effects: Vec::new(),
                        duration_ms: None,
                        output_bytes: Some(9_000),
                        truncated: true,
                    },
                }),
            ),
        ];
        let source = RunSource::Input { input: Vec::new() };
        let view = CoreAgentProjector::new(&blobs)
            .project_run_with_metadata(ProjectRun {
                state: &CoreAgentState::new(),
                entries: &entries,
                run_id,
                status: ApiRunStatus::Running,
                output: None,
                source: &source,
                started_at_ms: Some(1),
                finished_at_ms: None,
                usage: None,
                failure: None,
                earlier_events_omitted: false,
            })
            .await
            .expect("project run");
        let batch = &view.tool_batches[0];
        assert_eq!(batch.status, ToolItemStatus::Running);
        let status = |id: &str| {
            batch
                .calls
                .iter()
                .find(|call| call.call_id == id)
                .expect("call")
        };
        assert_eq!(status("waiting").status, ToolItemStatus::Requested);
        assert_eq!(status("started").status, ToolItemStatus::Running);
        assert_eq!(status("no_such_tool").status, ToolItemStatus::Unavailable);
        let finished = status("finished");
        assert_eq!(finished.status, ToolItemStatus::Failed);
        assert_eq!(finished.output_ref.as_deref(), Some(output_ref.as_str()));
        assert!(finished.output_preview_truncated);
        assert!(finished.arguments_preview_truncated);
        assert_eq!(finished.output_bytes, Some(9_000));
        assert!(finished.truncated);
        assert_eq!(status("waiting").output_ref, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_run_says_why_in_full_on_read_and_as_a_preview_on_its_summary() {
        let blobs = InMemoryBlobStore::new();
        let message = "é".repeat(RUN_SUMMARY_PREVIEW_BYTES);
        let message_ref = blobs.insert_text(&message).await;
        let failure = RunFailure {
            kind: RunFailureKind::ModelFailure,
            message_ref: Some(message_ref),
            entry_ids: Vec::new(),
        };
        let source = RunSource::Input { input: Vec::new() };
        let projector = CoreAgentProjector::new(&blobs);
        let view = projector
            .project_run_with_metadata(ProjectRun {
                state: &CoreAgentState::new(),
                entries: &[],
                run_id: RunId::new(1),
                status: ApiRunStatus::Failed,
                output: None,
                source: &source,
                started_at_ms: None,
                finished_at_ms: Some(1),
                usage: None,
                failure: Some(&failure),
                earlier_events_omitted: false,
            })
            .await
            .expect("project run");
        let full = view.failure.expect("failure");
        assert_eq!(full.kind, RunFailureKindView::ModelFailure);
        assert_eq!(full.message, message);
        assert!(!full.message_truncated);

        let record = harness::RunRecord {
            failure: Some(failure),
            ..terminal_run_record(RunId::new(1))
        };
        let summary = projector
            .project_run_summary(&CoreAgentState::new(), Some(&record), RunId::new(1))
            .await
            .expect("summary")
            .expect("found in the pruned record");
        let preview = summary.failure.expect("failure");
        assert_eq!(preview.kind, RunFailureKindView::ModelFailure);
        assert!(preview.message_truncated);
        assert!(preview.message.len() <= RUN_SUMMARY_PREVIEW_BYTES + "…".len());
        assert_eq!(
            projector
                .project_run_summary(&CoreAgentState::new(), Some(&record), RunId::new(2))
                .await
                .expect("summary"),
            None
        );
    }

    fn terminal_run_record(run_id: RunId) -> harness::RunRecord {
        harness::RunRecord {
            run_id,
            status: RunStatus::Failed,
            submission_id: None,
            submission_digest: 0,
            source: RunSource::Input { input: Vec::new() },
            first_seq: EventSeq::new(1),
            terminal_seq: EventSeq::new(2),
            accepted_at_ms: 1,
            started_at_ms: None,
            finished_at_ms: 2,
            output: None,
            failure: None,
            usage: None,
            notify_on_terminal: Vec::new(),
        }
    }

    #[test]
    fn integrated_session_projection_exposes_controller_ownership() {
        let mut state = CoreAgentState::new();
        state.workflow_tools.declaration_version = Some(1);
        state.workflow_tools.lifecycle_controller = Some(harness::WorkflowEndpointRef {
            workflow_id: "plugins/session-1".to_owned(),
            workflow_kind: "PluginSessionWorkflow".to_owned(),
        });

        assert_eq!(
            session_integration_to_api(&state),
            Some(SessionIntegrationInput {
                version: 1,
                lifecycle_controller: Some(WorkflowEndpointInput {
                    workflow_id: "plugins/session-1".to_owned(),
                    workflow_kind: "PluginSessionWorkflow".to_owned(),
                }),
                tools: Vec::new(),
            })
        );
        assert_eq!(session_integration_to_api(&CoreAgentState::new()), None);
    }

    #[test]
    fn integrated_session_projection_reuses_the_joined_completion_contract() {
        let mut state = CoreAgentState::new();
        state.workflow_tools.declaration_version = Some(1);
        let universe_id = "00000000-0000-0000-0000-000000000001"
            .parse()
            .expect("universe id");
        let receiver = harness::WorkflowEndpointRef {
            workflow_id: "plugins/session-1".to_owned(),
            workflow_kind: "plugin.session".to_owned(),
        };
        let input_schema_ref = BlobRef::from_bytes(br#"{"type":"object"}"#);
        let binding = harness::WorkflowToolBinding::admit(
            universe_id,
            harness::WorkflowToolDefinition {
                workflow_tool_id: harness::WorkflowToolId::new("message-send"),
                schema_revision: 1,
                semantic_type: "plugin.message.send.v1".to_owned(),
                tool: ToolSpec {
                    id: harness::ToolId::new("message_send"),
                    execution: Default::default(),
                    kind: ToolKind::Function(harness::FunctionToolSpec {
                        description_ref: None,
                        input_schema_ref,
                        output_schema_ref: None,
                        strict: Some(true),
                        provider_options_ref: None,
                    }),
                    parallelism: ToolParallelism::ParallelSafe,
                },
            },
            harness::WorkflowToolTarget::Bound {
                receiver: receiver.clone(),
                dispatch: harness::BoundWorkflowToolDispatch::Push,
            },
            harness::WorkflowToolCompletion::Joined {
                reply_schema_ref: None,
                deadline_after_ms: Some(30_000),
            },
        )
        .expect("joined binding");
        let mut system_definition = binding.definition.clone();
        system_definition.workflow_tool_id = harness::WorkflowToolId::new("agent-start");
        system_definition.semantic_type = "lightspeed.agent.start.v1".to_owned();
        system_definition.tool.id = harness::ToolId::new("agent.start");
        system_definition.tool.kind = ToolKind::Builtin(Default::default());
        let system_binding = harness::WorkflowToolBinding::admit(
            universe_id,
            system_definition,
            binding.target.clone(),
            binding.completion.clone(),
        )
        .expect("system builtin binding");
        state
            .workflow_tools
            .system_binding_ids
            .insert(system_binding.definition.workflow_tool_id.clone());
        state.workflow_tools.bindings.insert(
            system_binding.definition.workflow_tool_id.clone(),
            system_binding,
        );
        state
            .workflow_tools
            .bindings
            .insert(binding.definition.workflow_tool_id.clone(), binding);

        let projected = session_integration_to_api(&state).expect("integration projection");
        assert_eq!(projected.tools.len(), 1);
        assert_eq!(
            projected.tools[0].target,
            WorkflowToolTargetInput::Bound {
                receiver: WorkflowEndpointInput {
                    workflow_id: receiver.workflow_id,
                    workflow_kind: receiver.workflow_kind,
                },
                dispatch: BoundWorkflowToolDispatchInput::Push,
            }
        );
        assert_eq!(
            projected.tools[0].completion,
            WorkflowToolCompletionInput::Joined {
                reply_schema_ref: None,
                deadline_after_ms: Some(30_000),
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_content_full_text_is_projected_independently_of_preview() {
        let blobs = InMemoryBlobStore::new();
        let full = "héllo ".repeat(2000);
        let raw = serde_json::json!([
            {"type": "text", "text": &full[..7000]},
            {"type": "text", "text": &full[7000..], "citations": []}
        ]);
        let mut entry =
            json_entry(&blobs, 1, ANTHROPIC_MESSAGES_TEXT_BLOCKS_PROVIDER_KIND, raw).await;
        entry.kind = ContextEntryKind::Message {
            role: ContextMessageRole::Assistant,
        };
        entry.preview = Some("not the answer".to_owned());
        let content = entry.content.clone();
        let projected = CoreAgentProjector::new(&blobs)
            .project_context_entry(&entry, None)
            .await
            .expect("project message");
        assert!(!projected.text_truncated);
        assert_eq!(projected.text.as_deref(), Some(full.as_str()));
        assert_eq!(
            project_content_text(&blobs, &content)
                .await
                .expect("full text"),
            Some(full)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn content_projection_distinguishes_authored_json_native_json_and_media() {
        let blobs = InMemoryBlobStore::new();
        let authored = harness::ContentRef::text(blobs.insert_text("{\"answer\":42}").await);
        assert_eq!(
            project_content_text(&blobs, &authored)
                .await
                .expect("authored JSON"),
            Some("{\"answer\":42}".to_owned())
        );
        let mut content = harness::ContentRef {
            content_ref: blobs.insert_text("{\"answer\":42}").await,
            media_type: Some("application/json".to_owned()),
            provider_kind: Some(ANTHROPIC_MESSAGES_TEXT_BLOCKS_PROVIDER_KIND.to_owned()),
        };
        assert!(
            project_content_text(&blobs, &content).await.is_err(),
            "malformed recognized payload must fail"
        );
        content.provider_kind = Some("unknown.native_message".to_owned());
        assert!(
            project_content_text(&blobs, &content).await.is_err(),
            "unknown provider JSON must not leak as display text"
        );
        content.media_type = Some("image/png".to_owned());
        assert_eq!(
            project_content_text(&blobs, &content)
                .await
                .expect("binary media"),
            None
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_summaries_page_newest_first_with_explicit_continuation() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let mut state = CoreAgentState::new();
        for id in 1..=3 {
            state.runs.finished.push(harness::RunRecord {
                run_id: RunId::new(id),
                status: RunStatus::Completed,
                submission_id: None,
                submission_digest: 0,
                source: RunSource::Input { input: Vec::new() },
                first_seq: EventSeq::new(id * 2 - 1),
                terminal_seq: EventSeq::new(id * 2),
                accepted_at_ms: id,
                started_at_ms: Some(id + 10),
                finished_at_ms: id + 20,
                usage: None,
                output: None,
                failure: None,
                notify_on_terminal: Vec::new(),
            });
        }

        let (first, next, has_older) = projector
            .project_run_summaries(&state, &[], None, 2)
            .await
            .expect("first page");
        assert_eq!(
            first.iter().map(|run| run.id.as_str()).collect::<Vec<_>>(),
            vec!["run_3", "run_2"]
        );
        assert!(has_older);
        assert_eq!(next.as_deref(), Some("run_2"));

        let (last, next, has_older) = projector
            .project_run_summaries(&state, &[], Some(RunId::new(2)), 2)
            .await
            .expect("last page");
        assert_eq!(last[0].id, "run_1");
        assert!(!has_older);
        assert!(next.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn detailed_session_projects_lifecycle_controlled_catalog_flag() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let session_id = SessionId::new("integrated-session");
        let state = CoreAgentState::new();
        let record = SessionRecord {
            engine: Default::default(),
            revision: 1,
            summary: Default::default(),
            metadata: Default::default(),
            session_id: session_id.clone(),
            display_name: Some("Review".into()),
            display_name_source: Some(harness::storage::DisplayNameSource::Agent),
            lifecycle_status: harness::storage::SessionLifecycleStatus::New,
            closed_at_seq: None,
            closed_at_ms: None,
            activity: Default::default(),
            retention_root_session_id: session_id.clone(),
            delete_after_close_ms: None,
            delete_at_ms: None,
            lifecycle_controlled: true,
            head: None,
            source_session_id: None,
            source_seq: None,
            origin: None,
            created_at_ms: 1,
            updated_at_ms: 2,
        };
        let retention = SessionRetentionView {
            root_session_id: session_id.as_str().to_owned(),
            delete_after_close_ms: None,
            delete_at_ms: None,
        };

        let session = projector
            .project_session(ProjectSession {
                access: &api::ResourceAccessSummary {
                    visibility: api::Visibility::Universe,
                    created_by: Some(api::Attribution::Local),
                },
                session_id: &session_id,
                state: &state,
                record: &record,
                retention: &retention,
                chosen: None,
                run_limit: 20,
                run_cursor: None,
            })
            .await
            .expect("project detailed integrated session");

        assert!(session.0.lifecycle_controlled);
        assert_eq!(session.0.display_name.as_deref(), Some("Review"));
        assert_eq!(
            session.0.display_name_source,
            Some(api::DisplayNameSource::Agent)
        );
    }

    #[test]
    fn context_entries_for_run_reads_committed_entry_events() {
        let first = context_entry(
            1,
            ContextEntrySource::RunInput {
                run_id: RunId::new(1),
                input_index: 0,
            },
        );
        let second = context_entry(
            2,
            ContextEntrySource::RunInput {
                run_id: RunId::new(2),
                input_index: 0,
            },
        );
        let entries = vec![entry(1, vec![first]), entry(2, vec![second])];

        let projected = CoreAgentProjection::new(&entries).context_entries_for_run(RunId::new(1));

        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].entry_id, ContextEntryId::new(1));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn detached_acceptance_needs_no_blob_and_preparation_exposes_the_input() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let run_id = RunId::new(2);
        let promise_id = harness::PromiseId::new("promise_1");
        let result = BlobRef::from_bytes(b"result");
        let source = RunSource::DetachedPromise {
            promise_id: promise_id.clone(),
            status: harness::PromiseStatus::Resolved,
            payload_ref: Some(result.clone()),
            error_ref: None,
        };
        assert_eq!(
            projector
                .project_run_summary_source(Some(&source))
                .await
                .unwrap(),
            RunSummarySourceView::DetachedPromise {
                promise_id: promise_id.as_str().to_owned()
            }
        );
        let accepted = RunEvent::Accepted(harness::AcceptedRunEvent {
            run_id,
            source,
            submission_id: Some(promise_id.followup_submission_id()),
            run_config: Default::default(),
            model_facts: Default::default(),
            prepare_at_start: false,
            config_revision: 1,
            notify_on_terminal: Vec::new(),
            requested_by: None,
        });
        assert!(
            matches!(projector.project_event_kind(&CoreAgentEvent::Run(accepted)).await.unwrap(),
            SessionEventKindView::RunAccepted { source: RunAcceptedSourceView::DetachedPromise { promise_id }, .. } if promise_id == "promise_1")
        );
        let prepared = RunEvent::Prepared {
            run_id,
            model_facts: Default::default(),
            input: vec![ContextEntryInput {
                kind: ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                content: harness::ContentRef::text(result.clone()),
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }],
        };
        assert!(
            matches!(projector.project_event_kind(&CoreAgentEvent::Run(prepared)).await.unwrap(),
            SessionEventKindView::RunPrepared { input, .. } if input[0].content.blob_ref == result.as_str())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_session_shows_what_became_of_its_commands() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let promise_id = harness::PromiseId::new("promise_1");
        let promise = |source| harness::Promise {
            promise_id: promise_id.clone(),
            source,
            scope: harness::PromiseScope::Run {
                run_id: RunId::new(1),
            },
            ownership: harness::PromiseOwnership::Model,
            status: harness::PromiseStatus::Pending,
            payload_ref: None,
            error_ref: None,
            deadline_at_ms: None,
            notify: true,
            summary: None,
            delivered: false,
        };
        let output = BlobRef::from_bytes(b"output");
        let shown = || promise_id.as_str().to_owned();
        let summary = || Some("finished with exit code 1".to_owned());
        for (event, expected) in [
            (
                harness::PromiseEvent::Created {
                    promise: promise(harness::PromiseSource::Process {
                        environment_id: harness::EnvironmentId::new("env-1"),
                        process_id: "cmd-1".to_owned(),
                        command: "npm test".to_owned(),
                    }),
                },
                SessionEventKindView::PromiseCreated {
                    promise_id: shown(),
                    source: api::PromiseSourceKind::Command,
                    command: Some("npm test".to_owned()),
                },
            ),
            (
                harness::PromiseEvent::Created {
                    promise: promise(harness::PromiseSource::Timer { fire_at_ms: 1 }),
                },
                SessionEventKindView::PromiseCreated {
                    promise_id: shown(),
                    source: api::PromiseSourceKind::Timer,
                    command: None,
                },
            ),
            (
                harness::PromiseEvent::Resolved {
                    promise_id: promise_id.clone(),
                    payload_ref: Some(output.clone()),
                    summary: summary(),
                },
                SessionEventKindView::PromiseResolved {
                    promise_id: shown(),
                    payload_ref: Some(output.as_str().to_owned()),
                    summary: summary(),
                },
            ),
            (
                harness::PromiseEvent::Failed {
                    promise_id: promise_id.clone(),
                    error_ref: Some(output.clone()),
                    summary: None,
                },
                SessionEventKindView::PromiseFailed {
                    promise_id: shown(),
                    error_ref: Some(output.as_str().to_owned()),
                    summary: None,
                },
            ),
            (
                harness::PromiseEvent::Detached {
                    promise_id: promise_id.clone(),
                    notify: false,
                },
                SessionEventKindView::PromiseDetached {
                    promise_id: shown(),
                    notify: false,
                },
            ),
            (
                harness::PromiseEvent::Delivered {
                    promise_ids: vec![promise_id.clone()],
                },
                SessionEventKindView::PromiseDelivered {
                    promise_ids: vec![shown()],
                },
            ),
        ] {
            assert_eq!(
                projector
                    .project_event_kind(&CoreAgentEvent::Promise(event))
                    .await
                    .unwrap(),
                expected
            );
        }
        assert_eq!(
            projector
                .project_event_kind(&CoreAgentEvent::Run(RunEvent::RunningCommandsRaised {
                    run_id: RunId::new(1),
                    promise_ids: vec![promise_id.clone()],
                }))
                .await
                .unwrap(),
            SessionEventKindView::RunRunningCommandsRaised {
                run_id: "run_1".to_owned(),
                promise_ids: vec![shown()],
            }
        );
    }

    #[test]
    fn context_entry_input_projection_is_ref_backed() {
        let blob_ref = BlobRef::from_bytes(b"hello");
        let projected = project_context_entry_inputs(&[ContextEntryInput {
            kind: ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            content: harness::ContentRef::text(blob_ref.clone()),
            preview: Some("hello".to_owned()),
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        }]);

        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].content.blob_ref, blob_ref.as_str());
        assert_eq!(projected[0].content.mime.as_deref(), Some("text/plain"));
        assert!(matches!(
            projected[0].kind,
            ContextEntryKindView::Message {
                role: ContextMessageRoleView::User
            }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn input_projection_renders_binary_media_as_media_item() {
        let blobs = InMemoryBlobStore::new();
        let image_ref = blobs
            .put_bytes(vec![0xff, 0xd8, 0xff, 0xe0])
            .await
            .expect("store image bytes");
        let projector = CoreAgentProjector::new(&blobs);

        let projected = projector
            .project_input_entries(&[ContextEntryInput {
                kind: ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                content: harness::ContentRef {
                    content_ref: image_ref.clone(),
                    media_type: Some("image/jpeg".to_owned()),
                    provider_kind: None,
                },
                preview: Some("[image: photo.jpg]".to_owned()),
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }])
            .await
            .expect("project media input");

        assert_eq!(
            projected,
            vec![InputItem::Media {
                origin: None,
                blob_ref: image_ref.as_str().to_owned(),
                mime: "image/jpeg".to_owned(),
                kind: MediaKind::Image,
                name: Some("photo.jpg".to_owned()),
            }]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_failed_projects_its_message_and_never_the_kind_name() {
        let blobs = InMemoryBlobStore::new();
        harness::storage::ensure_harness_blobs(&blobs)
            .await
            .expect("engine blobs");
        let projector = CoreAgentProjector::new(&blobs);
        let failed = |kind, message_ref| {
            CoreAgentEvent::Run(RunEvent::Failed {
                run_id: harness::RunId::new(1),
                failure: RunFailure {
                    kind,
                    message_ref,
                    entry_ids: Vec::new(),
                },
            })
        };
        for (kind, view, message_ref, message) in [
            (
                RunFailureKind::LimitExceeded,
                RunFailureKindView::LimitExceeded,
                Some(harness::turn_limit_failure_ref()),
                harness::TURN_LIMIT_FAILURE_CONTENT,
            ),
            (
                RunFailureKind::ModelFailure,
                RunFailureKindView::ModelFailure,
                Some(harness::provider_cancelled_failure_ref()),
                harness::PROVIDER_CANCELLED_FAILURE_CONTENT,
            ),
            (
                RunFailureKind::OutputTruncated,
                RunFailureKindView::OutputTruncated,
                Some(harness::output_truncated_failure_ref()),
                harness::OUTPUT_TRUNCATED_FAILURE_CONTENT,
            ),
            (
                RunFailureKind::ContentFiltered,
                RunFailureKindView::ContentFiltered,
                Some(harness::content_filtered_failure_ref()),
                harness::CONTENT_FILTERED_FAILURE_CONTENT,
            ),
            (
                RunFailureKind::Internal,
                RunFailureKindView::Internal,
                Some(BlobRef::from_bytes(b"never stored")),
                UNREADABLE_RUN_FAILURE_MESSAGE,
            ),
            (
                RunFailureKind::ContextFailure,
                RunFailureKindView::ContextFailure,
                None,
                UNREADABLE_RUN_FAILURE_MESSAGE,
            ),
        ] {
            let projected = projector
                .project_event_kind(&failed(kind, message_ref))
                .await
                .expect("project run failure");
            assert_eq!(
                projected,
                SessionEventKindView::RunFailed {
                    run_id: api_run_id(harness::RunId::new(1)),
                    kind: view,
                    message: message.to_owned(),
                    entry_ids: Vec::new(),
                }
            );
            assert!(
                serde_json::to_value(&projected)
                    .expect("event serializes")
                    .get("entryIds")
                    .is_none(),
                "a failure about no entry omits the field"
            );
        }
    }

    /// A rejected run's failure names the entries it is about, under the ids
    /// the context shows them by, wherever the failure appears: the `runFailed`
    /// event, the run read in full and the run's summary.
    #[tokio::test(flavor = "current_thread")]
    async fn a_rejected_run_names_the_entries_its_rejection_is_about() {
        let blobs = InMemoryBlobStore::new();
        let message = "messages.3.content.1.image.source.base64: image exceeds 5 MB maximum";
        let failure = RunFailure {
            kind: RunFailureKind::RequestRejected,
            message_ref: Some(blobs.insert_text(message).await),
            entry_ids: vec![ContextEntryId::new(12), ContextEntryId::new(15)],
        };
        let entry_ids = vec!["item_12".to_owned(), "item_15".to_owned()];
        let projector = CoreAgentProjector::new(&blobs);

        let event = projector
            .project_event_kind(&CoreAgentEvent::Run(RunEvent::Failed {
                run_id: RunId::new(4),
                failure: failure.clone(),
            }))
            .await
            .expect("project run failure");
        assert_eq!(
            event,
            SessionEventKindView::RunFailed {
                run_id: api_run_id(RunId::new(4)),
                kind: RunFailureKindView::RequestRejected,
                message: message.to_owned(),
                entry_ids: entry_ids.clone(),
            }
        );
        assert_eq!(
            serde_json::to_value(&event).expect("event serializes"),
            serde_json::json!({
                "type": "runFailed",
                "runId": "run_4",
                "kind": "requestRejected",
                "message": message,
                "entryIds": ["item_12", "item_15"],
            })
        );

        let source = RunSource::Input { input: Vec::new() };
        let run = projector
            .project_run_with_metadata(ProjectRun {
                state: &CoreAgentState::new(),
                entries: &[],
                run_id: RunId::new(4),
                status: ApiRunStatus::Failed,
                output: None,
                source: &source,
                started_at_ms: None,
                finished_at_ms: Some(1),
                usage: None,
                failure: Some(&failure),
                earlier_events_omitted: false,
            })
            .await
            .expect("project run");
        let read = run.failure.expect("failure");
        assert_eq!(read.kind, RunFailureKindView::RequestRejected);
        assert_eq!(read.entry_ids, entry_ids);
        assert_eq!(
            serde_json::to_value(&read).expect("failure serializes"),
            serde_json::json!({
                "kind": "requestRejected",
                "message": message,
                "entryIds": ["item_12", "item_15"],
            })
        );

        let record = harness::RunRecord {
            failure: Some(failure),
            ..terminal_run_record(RunId::new(4))
        };
        let summary = projector
            .project_run_summary(&CoreAgentState::new(), Some(&record), RunId::new(4))
            .await
            .expect("summary")
            .expect("found in the pruned record");
        assert_eq!(summary.failure.expect("failure").entry_ids, entry_ids);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_queued_compaction_projects_its_own_event_and_keeps_the_revision() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        assert_eq!(
            projector
                .project_event_kind(&CoreAgentEvent::Context(ContextEvent::CompactionQueued {
                    base_revision: 7,
                }))
                .await
                .expect("project queued compaction"),
            SessionEventKindView::ContextCompactionQueued { base_revision: 7 }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_compaction_context_events_project_reason() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);

        let removed = projector
            .project_event_kind(&CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                base_revision: 7,
                entry_ids: vec![ContextEntryId::new(11), ContextEntryId::new(12)],
                reason: ContextRemovalReason::ProviderCompacted,
            }))
            .await
            .expect("project provider-compacted removal");
        assert_eq!(
            removed,
            SessionEventKindView::ContextEntriesRemoved {
                base_revision: 7,
                revision: 8,
                entry_ids: vec!["item_11".to_owned(), "item_12".to_owned()],
                reason: api::ContextRemovalReason::ProviderCompacted,
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawn_rejected_input_projects_its_reason() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);

        let removed = projector
            .project_event_kind(&CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                base_revision: 3,
                entry_ids: vec![ContextEntryId::new(5), ContextEntryId::new(6)],
                reason: ContextRemovalReason::InputRejected,
            }))
            .await
            .expect("project rejected-input removal");
        assert_eq!(
            removed,
            SessionEventKindView::ContextEntriesRemoved {
                base_revision: 3,
                revision: 4,
                entry_ids: vec!["item_5".to_owned(), "item_6".to_owned()],
                reason: api::ContextRemovalReason::InputRejected,
            }
        );
        assert_eq!(
            serde_json::to_value(&removed).expect("event serializes")["reason"],
            serde_json::json!("inputRejected")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn workflow_tool_config_projects_bounded_diagnostics() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let universe_id = "00000000-0000-0000-0000-000000000001";
        let config_event: harness::WorkflowToolConfigEvent =
            serde_json::from_value(serde_json::json!({
                "declared_bindings_admitted": {
                    "session_universe_id": universe_id,
                    "declaration_version": 1,
                    "lifecycle_controller": {
                        "workflow_id": "global controller/work-1",
                        "workflow_kind": "agent_work",
                    },
                    "creation_fingerprint": "dsc:sha256:test",
                    "bindings": [],
                }
            }))
            .expect("decode workflow tool config event");
        let projected = projector
            .project_event_kind(&CoreAgentEvent::WorkflowToolConfig(config_event))
            .await
            .expect("project integrated-session tools");

        assert_eq!(
            projected,
            SessionEventKindView::WorkflowToolsConfigured {
                lifecycle_controller_workflow_kind: Some("agent_work".to_owned()),
                creation_fingerprint: "dsc:sha256:test".to_owned(),
                workflow_tool_ids: Vec::new(),
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn workflow_tool_events_project_refs_without_inlining_arguments() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let arguments_ref = BlobRef::from_bytes(br#"{"status":"complete"}"#);
        let error_ref = BlobRef::from_bytes(b"delivery failed");
        let invocation_id = format!("wti:sha256:{}", "a".repeat(64));
        let invoked: harness::WorkflowToolEvent = serde_json::from_value(serde_json::json!({
            "invoked": {
                "invocation": {
                    "invocation_id": invocation_id,
                    "workflow_tool_id": "report",
                    "semantic_type": "lightspeed.work.report.v1",
                    "schema_revision": 1,
                    "binding_fingerprint": "wtb:sha256:test",
                    "session_universe_id": "00000000-0000-0000-0000-000000000001",
                    "session_id": "session-1",
                    "run_id": 2,
                    "turn_id": 3,
                    "tool_batch_id": 4,
                    "tool_call_id": "call-5",
                    "arguments_ref": arguments_ref,
                }
            }
        }))
        .expect("decode invoked event");
        let projected = projector
            .project_event_kind(&CoreAgentEvent::WorkflowTool(invoked))
            .await
            .expect("project invoked event");
        assert_eq!(
            projected,
            SessionEventKindView::WorkflowToolInvoked {
                invocation_id: invocation_id.clone(),
                workflow_tool_id: "report".to_owned(),
                semantic_type: "lightspeed.work.report.v1".to_owned(),
                schema_revision: 1,
                binding_fingerprint: "wtb:sha256:test".to_owned(),
                run_id: api_run_id(RunId::new(2)),
                turn_id: "turn_3".to_owned(),
                batch_id: "tool_batch_4".to_owned(),
                call_id: "call-5".to_owned(),
                arguments_ref: arguments_ref.as_str().to_owned(),
                completion_promises: None,
            }
        );

        let failed = harness::WorkflowToolEvent::DeliveryFailed {
            invocation_id: harness::WorkflowToolInvocationId::new(invocation_id.clone()),
            error_ref: error_ref.clone(),
        };
        let projected = projector
            .project_event_kind(&CoreAgentEvent::WorkflowTool(failed))
            .await
            .expect("project failed delivery");
        assert_eq!(
            projected,
            SessionEventKindView::WorkflowToolDeliveryFailed {
                invocation_id,
                error_ref: error_ref.as_str().to_owned(),
            }
        );

        let completed = projector
            .project_event_kind(&CoreAgentEvent::Tool(ToolEvent::CallCompleted {
                run_id: RunId::new(2),
                turn_id: TurnId::new(3),
                batch_id: ToolBatchId::new(4),
                result: harness::ToolCallResult {
                    duration_ms: None,
                    output_bytes: None,
                    truncated: false,
                    call_id: harness::ToolCallId::new("call-5"),
                    status: harness::ToolCallStatus::Succeeded,
                    output_ref: None,
                    model_visible_context_entries: Vec::new(),
                    error_ref: None,
                    effects: vec![harness::ToolEffect {
                        kind: harness::WORKFLOW_TOOL_INVOKE_EFFECT_KIND.to_owned(),
                        data: Default::default(),
                        refs: Default::default(),
                    }],
                },
            }))
            .await
            .expect("project tool completion");
        assert!(matches!(
            completed,
            SessionEventKindView::ToolCallCompleted { effects, .. } if effects.is_empty()
        ));
    }

    #[test]
    fn an_effects_refs_stay_in_the_data_the_api_shows() {
        let snapshot = harness::BlobRef::from_bytes(b"workspace head");
        let views = tool_effects_to_api(&[harness::ToolEffect {
            kind: "vfs.workspace_commit".to_owned(),
            data: BTreeMap::from([("revision".to_owned(), "2".to_owned())]),
            refs: BTreeMap::from([("snapshot_ref".to_owned(), snapshot.clone())]),
        }]);
        assert_eq!(
            views[0].data,
            BTreeMap::from([
                ("revision".to_owned(), "2".to_owned()),
                ("snapshot_ref".to_owned(), snapshot.to_string()),
            ])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn code_tool_progress_preserves_identity_and_status_without_internal_payloads() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let event = CoreAgentEvent::CodeTool(harness::CodeToolEvent::CallCompleted {
            origin: harness::CodeToolOrigin {
                execution_id: "execution-1".to_owned(),
                request_id: "request-2".to_owned(),
            },
            result: harness::ToolInvocationResult {
                call_id: harness::ToolCallId::new("code-tool:opaque"),
                status: harness::ToolCallStatus::Failed,
                output_ref: Some(harness::BlobRef::from_bytes(b"private output")),
                error_ref: Some(harness::BlobRef::from_bytes(b"private error")),
                model_visible_context_entries: vec![],
                effects: vec![harness::ToolEffect {
                    kind: "private-effect".to_owned(),
                    data: Default::default(),
                    refs: Default::default(),
                }],
                duration_ms: None,
                output_bytes: None,
                truncated: false,
            }
            .into(),
        });
        let projected = projector.project_event_kind(&event).await.unwrap();
        assert_eq!(
            serde_json::to_value(projected).unwrap(),
            serde_json::json!({
                "type": "codeToolProgress",
                "executionId": "execution-1",
                "requestId": "request-2",
                "phase": "callCompleted",
                "status": "failed"
            })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_context_item_exposes_debug_metadata() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        blobs
            .put_bytes(br#"{"type":"compaction","id":"item_compaction_1"}"#.to_vec())
            .await
            .expect("store native item");
        let item = ContextEntry {
            entry_id: ContextEntryId::new(42),
            key: None,
            kind: ContextEntryKind::ProviderOpaque,
            source: ContextEntrySource::AssistantOutput {
                run_id: RunId::new(7),
                turn_id: TurnId::new(8),
            },
            content: harness::ContentRef {
                content_ref: BlobRef::from_bytes(
                    br#"{"type":"compaction","id":"item_compaction_1"}"#,
                ),
                media_type: Some("application/json".to_owned()),
                provider_kind: Some("openai.responses.compaction".to_owned()),
            },
            preview: Some("OpenAI Responses compaction item".to_owned()),
            origin: None,
            provenance_ref: None,
            token_estimate: Some(TokenEstimate {
                tokens: 123,
                quality: TokenEstimateQuality::ProviderCounted,
            }),
            supersedes: None,
        };

        let projected = projector
            .project_context_entry(&item, None)
            .await
            .expect("project provider context entry");

        assert_eq!(
            projected,
            ContextEntryView {
                id: "item_42".to_owned(),
                key: None,
                kind: ContextEntryKindView::ProviderOpaque,
                content: api::ContentRefView {
                    blob_ref: BlobRef::from_bytes(
                        br#"{"type":"compaction","id":"item_compaction_1"}"#
                    )
                    .as_str()
                    .to_owned(),
                    mime: Some("application/json".to_owned()),
                    provider_kind: Some("openai.responses.compaction".to_owned()),
                    media_ref: None,
                },
                origin: None,
                provenance_ref: None,
                preview: Some("OpenAI Responses compaction item".to_owned()),
                provider_item_id: Some("item_compaction_1".to_owned()),
                token_estimate: Some(TokenEstimateView {
                    tokens: 123,
                    quality: TokenEstimateQualityView::ProviderCounted,
                }),
                text: None,
                text_truncated: false,
                display: None,
                citations: Vec::new(),
                source: Some(ContextEntrySourceView::AssistantOutput {
                    run_id: "run_7".to_owned(),
                    turn_id: "turn_8".to_owned(),
                }),
                supersedes: None,
                superseded_by: None,
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_context_item_projects_mcp_call_display() {
        let blobs = InMemoryBlobStore::new();
        let content_ref = blobs
            .put_bytes(
                br#"{"id":"mcp_1","type":"mcp_call","server_label":"echo","name":"echo","arguments":"{\"data\":\"simba\"}","output":"Echoing your input: simba","error":null,"status":"completed"}"#
                    .to_vec(),
            )
            .await
            .expect("store mcp call");
        let projector = CoreAgentProjector::new(&blobs);
        let item = ContextEntry {
            entry_id: ContextEntryId::new(43),
            key: None,
            kind: ContextEntryKind::ProviderOpaque,
            source: ContextEntrySource::AssistantOutput {
                run_id: RunId::new(7),
                turn_id: TurnId::new(8),
            },
            content: harness::ContentRef {
                content_ref: content_ref.clone(),
                media_type: Some("application/json".to_owned()),
                provider_kind: Some(OPENAI_RESPONSES_MCP_CALL_PROVIDER_KIND.to_owned()),
            },
            preview: Some("OpenAI Responses MCP tool call: echo.echo".to_owned()),
            origin: None,
            provenance_ref: None,
            token_estimate: None,
            supersedes: None,
        };

        let projected = projector
            .project_context_entry(&item, None)
            .await
            .expect("project mcp provider context entry");

        assert_eq!(
            projected,
            ContextEntryView {
                id: "item_43".to_owned(),
                key: None,
                kind: ContextEntryKindView::ProviderOpaque,
                content: api::ContentRefView {
                    blob_ref: content_ref.as_str().to_owned(),
                    mime: Some("application/json".to_owned()),
                    provider_kind: Some(OPENAI_RESPONSES_MCP_CALL_PROVIDER_KIND.to_owned()),
                    media_ref: None,
                },
                origin: None,
                provenance_ref: None,
                preview: Some("OpenAI Responses MCP tool call: echo.echo".to_owned()),
                provider_item_id: Some("mcp_1".to_owned()),
                token_estimate: None,
                text: None,
                text_truncated: false,
                display: Some(ProviderContextDisplayView {
                    summary: ToolCallDisplayView {
                        group: ToolCallDisplayGroup::Mcp,
                        verb: "echo".to_owned(),
                        target: Some("echo".to_owned()),
                        detail: None,
                    },
                    tool_name: "echo.echo".to_owned(),
                    status: ToolItemStatus::Succeeded,
                    is_error: false,
                    arguments: Some(r#"{"data":"simba"}"#.to_owned()),
                    output: Some("Echoing your input: simba".to_owned()),
                    error: None,
                    duration_ms: None,
                }),
                citations: Vec::new(),
                source: Some(ContextEntrySourceView::AssistantOutput {
                    run_id: "run_7".to_owned(),
                    turn_id: "turn_8".to_owned(),
                }),
                supersedes: None,
                superseded_by: None,
            }
        );
    }

    fn assistant_output_entry(
        entry_id: u64,
        kind: ContextEntryKind,
        content_ref: BlobRef,
        provider_kind: &str,
    ) -> ContextEntry {
        ContextEntry {
            entry_id: ContextEntryId::new(entry_id),
            key: None,
            kind,
            source: ContextEntrySource::AssistantOutput {
                run_id: RunId::new(7),
                turn_id: TurnId::new(8),
            },
            content: harness::ContentRef {
                content_ref,
                media_type: None,
                provider_kind: Some(provider_kind.to_owned()),
            },
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
            supersedes: None,
        }
    }

    async fn json_entry(
        blobs: &InMemoryBlobStore,
        entry_id: u64,
        provider_kind: &str,
        value: serde_json::Value,
    ) -> ContextEntry {
        let content_ref = blobs
            .put_bytes(serde_json::to_vec(&value).expect("encode provider JSON"))
            .await
            .expect("store provider JSON");
        let mut entry = assistant_output_entry(
            entry_id,
            ContextEntryKind::ProviderOpaque,
            content_ref,
            provider_kind,
        );
        entry.content.media_type = Some("application/json".to_owned());
        entry
    }

    #[tokio::test(flavor = "current_thread")]
    async fn anthropic_native_message_projects_its_text_and_citations() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let mut cited = json_entry(
            &blobs,
            44,
            ANTHROPIC_MESSAGES_TEXT_BLOCKS_PROVIDER_KIND,
            serde_json::json!([{
                "type": "text",
                "text": "A sourced answer.",
                "citations": [{
                    "type": "web_search_result_location",
                    "url": "https://example.com/source",
                    "title": "Example source",
                    "cited_text": "A sourced answer",
                    "encrypted_index": "provider-only"
                }, {
                    "type": "web_search_result_location",
                    "url": "https://example.com/source",
                    "title": "Example source again",
                    "encrypted_index": "provider-only"
                }]
            }]),
        )
        .await;

        cited.kind = ContextEntryKind::Message {
            role: ContextMessageRole::Assistant,
        };
        let projected = projector
            .project_context_state(0, &[cited])
            .await
            .expect("project cited message");

        assert_eq!(
            projected.entries[0].text.as_deref(),
            Some("A sourced answer.")
        );
        assert_eq!(
            projected.entries[0].citations,
            vec![api::CitationView {
                url: "https://example.com/source".to_owned(),
                title: Some("Example source".to_owned()),
                cited_text: Some("A sourced answer".to_owned()),
            }]
        );
        assert_eq!(projected.entries.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn anthropic_fetch_citations_resolve_against_the_turn_fetch_result() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let fetched = json_entry(
            &blobs,
            42,
            ANTHROPIC_MESSAGES_SERVER_TOOL_RESULT_PROVIDER_KIND,
            serde_json::json!({
                "type": "web_fetch_tool_result",
                "tool_use_id": "srvtoolu_1",
                "content": {
                    "type": "web_fetch_result",
                    "url": "https://example.com/fetched-source",
                    "content": { "type": "document", "source": { "type": "text", "data": "body" } }
                }
            }),
        )
        .await;
        let mut cited = json_entry(
            &blobs,
            44,
            ANTHROPIC_MESSAGES_TEXT_BLOCKS_PROVIDER_KIND,
            serde_json::json!([{
                "type": "text",
                "text": "A fetched answer.",
                "citations": [{
                    "type": "char_location",
                    "document_index": 0,
                    "document_title": "Fetched source",
                    "cited_text": "A fetched answer"
                }]
            }]),
        )
        .await;

        cited.kind = ContextEntryKind::Message {
            role: ContextMessageRole::Assistant,
        };
        let projected = projector
            .project_context_state(0, &[fetched, cited])
            .await
            .expect("project fetch citation");

        assert_eq!(
            projected.entries[1].citations,
            vec![api::CitationView {
                url: "https://example.com/fetched-source".to_owned(),
                title: Some("Fetched source".to_owned()),
                cited_text: Some("A fetched answer".to_owned()),
            }]
        );
        assert!(projected.entries[0].citations.is_empty());
        assert_eq!(projected.entries.len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn openai_native_message_projects_its_text_and_citations() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let mut cited = json_entry(
            &blobs,
            44,
            OPENAI_RESPONSES_MESSAGE_PROVIDER_KIND,
            serde_json::json!({
                "type": "message",
                "content": [{
                    "type": "output_text",
                    "text": "A sourced answer.",
                    "annotations": [{
                        "type": "url_citation",
                        "start_index": 0,
                        "end_index": 16,
                        "url": "https://example.com/openai-source",
                        "title": "OpenAI source"
                    }]
                }]
            }),
        )
        .await;

        cited.kind = ContextEntryKind::Message {
            role: ContextMessageRole::Assistant,
        };
        let projected = projector
            .project_event_kind(&CoreAgentEvent::Context(ContextEvent::EntriesApplied {
                retain_catalog_history: false,
                base_revision: 0,
                entries: vec![cited],
            }))
            .await
            .expect("project cited context event");

        let SessionEventKindView::ContextEntriesApplied { entries, .. } = projected else {
            panic!("expected context entries applied");
        };
        assert_eq!(
            entries[0].citations,
            vec![api::CitationView {
                url: "https://example.com/openai-source".to_owned(),
                title: Some("OpenAI source".to_owned()),
                cited_text: Some("A sourced answer".to_owned()),
            }]
        );
        assert_eq!(entries.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn anthropic_server_tool_use_projects_as_a_search_step() {
        let blobs = InMemoryBlobStore::new();
        let content_ref = blobs
            .put_bytes(
                serde_json::to_vec(&serde_json::json!({
                    "type": "server_tool_use",
                    "id": "srvtoolu_1",
                    "name": "web_search",
                    "input": { "query": "lightspeed agent runtime" }
                }))
                .expect("encode server tool use"),
            )
            .await
            .expect("store server tool use");
        let projector = CoreAgentProjector::new(&blobs);
        let item = assistant_output_entry(
            44,
            ContextEntryKind::ProviderOpaque,
            content_ref,
            ANTHROPIC_MESSAGES_SERVER_TOOL_USE_PROVIDER_KIND,
        );

        let view = projector
            .project_context_entry(&item, None)
            .await
            .expect("project server tool use");

        let display = view.display.expect("server tool display");
        assert_eq!(display.tool_name, "web_search");
        assert_eq!(display.status, ToolItemStatus::Succeeded);
        assert_eq!(display.summary.verb, "Search");
        assert_eq!(
            display.summary.target.as_deref(),
            Some("lightspeed agent runtime")
        );
        assert!(view.citations.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn openai_web_search_call_projects_as_a_search_step() {
        let blobs = InMemoryBlobStore::new();
        let content_ref = blobs
            .put_bytes(
                serde_json::to_vec(&serde_json::json!({
                    "id": "ws_1",
                    "type": "web_search_call",
                    "status": "completed",
                    "action": { "type": "search", "query": "lightspeed agent runtime" }
                }))
                .expect("encode web search call"),
            )
            .await
            .expect("store web search call");
        let projector = CoreAgentProjector::new(&blobs);
        let item = assistant_output_entry(
            45,
            ContextEntryKind::ProviderOpaque,
            content_ref,
            OPENAI_RESPONSES_WEB_SEARCH_CALL_PROVIDER_KIND,
        );

        let view = projector
            .project_context_entry(&item, None)
            .await
            .expect("project web search call");

        let display = view.display.expect("web search display");
        assert_eq!(display.tool_name, "web_search");
        assert_eq!(display.status, ToolItemStatus::Succeeded);
        assert_eq!(display.summary.verb, "Search");
        assert_eq!(
            display.summary.target.as_deref(),
            Some("lightspeed agent runtime")
        );
    }

    #[test]
    fn a_session_config_projects_field_by_field() {
        let minimal = SessionConfig::new(ModelSelection {
            api_kind: ProviderApiKind::AnthropicMessages,
            provider_id: "anthropic".to_owned(),
            model: "claude".to_owned(),
        });
        let model = json!({
            "providerId": "anthropic",
            "apiKind": "anthropic:messages",
            "model": "claude",
        });
        assert_eq!(
            serde_json::to_value(active_config_to_api(&minimal)).unwrap(),
            json!({ "model": model })
        );

        let mut config = SessionConfig {
            options: harness::ModelOptions {
                reasoning_effort: Some("high".to_owned()),
                max_output_tokens: Some(2048),
                processing_tier: None,
                parallel_tool_use: Some(false),
                input_limit_tokens: Some(100_000),
                compaction: Some(CompactionPolicy::Disabled),
                tool_choice: Some(harness::ToolChoice::RequiredAny),
            },
            environment: Some(harness::SessionEnvironment {
                environment_id: "env_1".to_owned(),
                directory: Some("shop".to_owned()),
            }),
            environment_use: Some(harness::EnvironmentUse {
                access: harness::EnvironmentAccess::Exec,
                instructions: true,
                skills: false,
                mcp_servers: true,
            }),
            mcp_servers: vec!["linear".to_owned()],
            agents: Some(harness::AgentsConfig {
                profiles: harness::Selection::Listed(vec!["researcher".to_owned()]),
                ..Default::default()
            }),
            universe: Some(harness::UniverseConfig {
                environments: harness::Selection::ALL,
                ..Default::default()
            }),
            models: harness::Selection::ALL,
            tools: harness::ToolsConfig {
                web_fetch: true,
                web_search: Some(harness::WebSearchConfig {
                    allowed_domains: vec!["example.com".to_owned()],
                    blocked_domains: Vec::new(),
                }),
                timers: true,
                code_mode: Some(Default::default()),
            },
            ..minimal
        };
        let mut model = model;
        model["options"] = json!({
            "reasoningEffort": "high",
            "maxOutputTokens": 2048,
            "parallelToolUse": false,
            "inputLimitTokens": 100_000,
            "compaction": { "mode": "disabled" },
        });
        assert_eq!(
            serde_json::to_value(active_config_to_api(&config)).unwrap(),
            json!({
                "model": model,
                "environment": { "environmentId": "env_1", "directory": "shop" },
                "environmentUse": { "access": "exec", "instructions": true, "mcpServers": true },
                "mcpServers": ["linear"],
                "universe": { "environments": "all" },
                "models": "all",
                "agents": { "profiles": ["researcher"], "maxDepth": 2, "maxConcurrent": 8 },
                "tools": {
                    "webFetch": true,
                    "webSearch": { "allowedDomains": ["example.com"] },
                    "timers": true,
                    "codeMode": { "timeoutMs": 60_000, "maxToolCalls": 128 },
                },
            })
        );

        config.environment = None;
        config.environment_use = None;
        config.workspaces = Some(harness::WorkspacesConfig {
            attached: vec![harness::WorkspaceAttachment {
                path: "/notes".to_owned(),
                workspace_id: "notes".to_owned(),
                access: harness::WorkspaceAccess::Edit,
            }],
            instructions: false,
            skills: true,
        });
        assert_eq!(
            serde_json::to_value(active_config_to_api(&config).workspaces).unwrap(),
            json!({
                "attached": [{ "path": "/notes", "workspaceId": "notes", "access": "edit" }],
                "skills": true,
            })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_changed_and_a_refused_configuration_name_what_they_were_made_from() {
        let blobs = InMemoryBlobStore::new();
        let projector = CoreAgentProjector::new(&blobs);
        let origin = harness::ConfigOrigin {
            config_revision: 2,
            profile_id: Some("coder".to_owned()),
            profile_revision: Some(7),
        };
        let mut config = responses_config(None);
        config.environment = Some(harness::SessionEnvironment {
            environment_id: "env_1".to_owned(),
            directory: None,
        });
        let public = json!({ "configRevision": 2, "profileId": "coder", "profileRevision": 7 });
        let changed = CoreAgentLifecycleEvent::ConfigChanged {
            config,
            revision: 3,
            origin: origin.clone(),
        };
        let refused = CoreAgentLifecycleEvent::ConfigRefused {
            origin,
            message: "another provider".to_owned(),
        };
        let mut projected = Vec::new();
        for event in [changed, refused] {
            let event = CoreAgentEvent::Lifecycle(event);
            projected.push(projector.project_event_kind_at(&event, 1).await.unwrap());
        }
        let SessionEventKindView::SessionConfigChanged {
            revision: 3,
            environment_id,
            origin,
            ..
        } = &projected[0]
        else {
            panic!("a changed configuration: {:?}", projected[0]);
        };
        assert_eq!(environment_id.as_deref(), Some("env_1"));
        assert_eq!(serde_json::to_value(origin).unwrap(), public);
        let SessionEventKindView::SessionConfigRefused { origin, message } = &projected[1] else {
            panic!("a refusal: {:?}", projected[1]);
        };
        assert_eq!(serde_json::to_value(origin).unwrap(), public);
        assert_eq!(message, "another provider");
    }

    #[test]
    fn session_origin_projects_lineage_and_pinned_limits() {
        let origin = harness::storage::SessionOrigin {
            kind: harness::storage::SessionOriginKind::Subagent,
            parent_session_id: harness::SessionId::new("parent"),
            parent_run_id: 7,
            root_session_id: harness::SessionId::new("root"),
            depth: 2,
            invocation_id: "wti_1".to_owned(),
            agent: harness::storage::SubagentOriginAgent::Profile {
                profile_id: "reviewer".to_owned(),
                profile_revision: 4,
            },
            limits: harness::SubagentLimits::default(),
        };
        let projected = session_origin_to_api(&origin).expect("project origin");
        assert_eq!(projected.kind, api::SessionOriginKind::Subagent);
        assert_eq!(projected.parent_session_id, "parent");
        assert_eq!(projected.parent_run_id, "run_7");
        assert_eq!(projected.root_session_id, "root");
        assert_eq!(projected.depth, 2);
        assert_eq!(
            projected.agent,
            api::SubagentAgentPin::Profile {
                profile_id: api::ProfileId::new("reviewer"),
                revision: 4
            }
        );
        assert_eq!(
            projected.limits,
            subagent_limits_to_api(harness::SubagentLimits::default())
        );
        let external = harness::storage::SessionOrigin {
            agent: harness::storage::SubagentOriginAgent::External {
                external: harness::SubagentExternalConfig {
                    environment_id: "env-local".into(),
                    agent_id: "codex".into(),
                },
            },
            ..origin
        };
        assert_eq!(
            serde_json::to_value(session_origin_to_api(&external).unwrap().agent).unwrap(),
            serde_json::json!({
                "external": { "environmentId": "env-local", "agentId": "codex" }
            })
        );
    }

    #[test]
    fn api_kinds_have_one_spelling() {
        for kind in [
            ProviderApiKind::OpenAiResponses,
            ProviderApiKind::AnthropicMessages,
            ProviderApiKind::OpenAiCompletions,
        ] {
            let spelled = api_kind_to_str(&kind);
            assert_eq!(api_kind_from_str(spelled).unwrap(), kind);
            assert!(api_kind_from_str(&spelled.replace(':', "_")).is_err());
        }
    }

    fn entry(seq: u64, entries: Vec<ContextEntry>) -> CoreAgentEntry {
        CoreAgentEntry {
            position: SessionPosition {
                seq: EventSeq::new(seq),
            },
            observed_at_ms: seq,
            joins: CoreAgentJoins::default(),
            event: CoreAgentEvent::Context(ContextEvent::EntriesApplied {
                retain_catalog_history: false,
                base_revision: seq - 1,
                entries,
            }),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tool_media_entries_project_onto_their_call_with_handles() {
        let blobs = InMemoryBlobStore::new();
        let projector = crate::CoreAgentProjector::new(&blobs);
        let tool_source = ContextEntrySource::Tool {
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: Some(ToolBatchId::new(1)),
        };
        let result_ref = blobs.put_bytes(b"[image 1 ...]".to_vec()).await.unwrap();
        let png_ref = blobs.put_bytes(b"png".to_vec()).await.unwrap();
        let pdf_ref = blobs.put_bytes(b"%PDF".to_vec()).await.unwrap();
        let mut result = context_entry(1, tool_source.clone());
        result.kind = ContextEntryKind::ToolResult {
            call_id: harness::ToolCallId::new("call_1"),
            is_error: false,
        };
        result.content = harness::ContentRef::text(result_ref);
        let mut image = context_entry(2, tool_source.clone());
        image.content = harness::ContentRef {
            content_ref: png_ref.clone(),
            media_type: Some("image/png".into()),
            provider_kind: None,
        };
        image.preview = Some("[image]".into());
        let mut pdf = context_entry(3, tool_source.clone());
        pdf.content = harness::ContentRef {
            content_ref: pdf_ref.clone(),
            media_type: Some("application/pdf".into()),
            provider_kind: None,
        };
        pdf.preview = Some("[document: report.pdf]".into());
        let mut unrelated = context_entry(
            4,
            ContextEntrySource::RunInput {
                run_id: RunId::new(1),
                input_index: 0,
            },
        );
        unrelated.content = harness::ContentRef {
            content_ref: png_ref.clone(),
            media_type: Some("image/png".into()),
            provider_kind: None,
        };
        let entries = [&result, &image, &pdf, &unrelated];

        let projected = projector
            .project_tool_results_for_run(&entries)
            .await
            .expect("project");
        let call = projected.get("call_1").expect("call result");
        assert_eq!(
            call.media.len(),
            2,
            "run-input media never attaches to a call"
        );
        assert_eq!(call.media[0].blob_ref, png_ref.as_str());
        assert_eq!(call.media[0].kind, MediaKind::Image);
        assert_eq!(call.media[0].name, None);
        assert_eq!(call.media[1].mime, "application/pdf");
        assert_eq!(call.media[1].kind, MediaKind::Document);
        assert_eq!(call.media[1].name.as_deref(), Some("report.pdf"));
        assert_eq!(
            content_ref_to_api(&image.content).media_ref,
            Some(harness::content_refs::written_ref(&png_ref, None, None))
        );
        assert_eq!(content_ref_to_api(&result.content).media_ref, None);
    }

    fn context_entry(id: u64, source: ContextEntrySource) -> ContextEntry {
        ContextEntry {
            entry_id: ContextEntryId::new(id),
            key: None,
            kind: ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            source,
            content: harness::ContentRef {
                content_ref: BlobRef::default(),
                media_type: None,
                provider_kind: None,
            },
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
            supersedes: None,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_run_ended_with_its_batch_open_reports_no_pending_or_running_work() {
        let blobs = InMemoryBlobStore::new();
        let arguments_ref = blobs.insert_text("{}").await;
        let run_id = RunId::new(1);
        let turn_id = harness::TurnId::new(1);
        let batch_id = harness::ToolBatchId::new(1);
        let call_id = harness::ToolCallId::new("call_1");
        let event = |seq: u64, event: CoreAgentEvent| CoreAgentEntry {
            position: SessionPosition {
                seq: EventSeq::new(seq),
            },
            observed_at_ms: seq,
            joins: CoreAgentJoins::default(),
            event,
        };
        let interaction_id = harness::InteractionId::new("interaction_1");
        let entries = [
            event(
                1,
                CoreAgentEvent::Tool(ToolEvent::BatchStarted {
                    run_id,
                    turn_id,
                    batch_id,
                    toolset_revision: 0,
                    calls: vec![harness::ObservedToolCall {
                        call_id: call_id.clone(),
                        target: None,
                        tool_name: harness::ToolName::new("mcp_echo__hello"),
                        provider_kind: None,
                        arguments_ref: arguments_ref.clone(),
                        native_call_ref: None,
                    }],
                }),
            ),
            event(
                2,
                CoreAgentEvent::Interaction(harness::InteractionEvent::Requested {
                    interaction: harness::InteractionRequest {
                        interaction_id: interaction_id.clone(),
                        run_id,
                        kind: harness::InteractionKind::Approval,
                        fields: Vec::new(),
                        subject: harness::InteractionSubject::McpToolCall {
                            server_id: "echo".into(),
                            server_label: "echo".into(),
                            tool_name: "hello".into(),
                            arguments_ref: arguments_ref.clone(),
                        },
                        continuation: harness::InteractionContinuation::RuntimeMcp {
                            batch_id,
                            call_id,
                        },
                    },
                }),
            ),
            event(
                3,
                CoreAgentEvent::Interaction(harness::InteractionEvent::Expired {
                    interaction_id,
                    run_id,
                }),
            ),
            event(
                4,
                CoreAgentEvent::Run(harness::RunEvent::ForceCancelled { run_id }),
            ),
        ];
        let source = RunSource::Input { input: Vec::new() };
        let view = CoreAgentProjector::new(&blobs)
            .project_run_with_metadata(ProjectRun {
                state: &CoreAgentState::new(),
                entries: &entries,
                run_id,
                status: ApiRunStatus::Cancelled,
                output: None,
                source: &source,
                started_at_ms: Some(1),
                finished_at_ms: Some(4),
                usage: None,
                failure: None,
                earlier_events_omitted: false,
            })
            .await
            .expect("project run");
        assert!(view.pending_interactions.is_empty());
        assert_eq!(view.tool_batches[0].status, ToolItemStatus::Cancelled);
        assert_eq!(
            view.tool_batches[0].calls[0].status,
            ToolItemStatus::Cancelled
        );
    }

    fn state_with_mcp_approval() -> (CoreAgentState, harness::InteractionId) {
        let mut state = CoreAgentState::new();
        state.lifecycle.status = CoreAgentStatus::Open;
        let run_id = RunId::new(1);
        let mut run = harness::ActiveRun {
            context_recovery: Default::default(),
            run_id,
            status: RunStatus::Running,
            submission_id: None,
            source: RunSource::Input { input: Vec::new() },
            input_entry_ids: Vec::new(),
            input_consumed_by_turn_id: None,
            input_delivered: false,
            run_config: Default::default(),
            model_facts: Default::default(),
            awaiting_preparation: false,
            config_revision: 0,
            first_seq: EventSeq::new(1),
            accepted_at_ms: 1,
            started_at_ms: Some(1),
            usage: None,
            steering: Vec::new(),
            turns: BTreeMap::new(),
            turn_count: 0,
            entry_guard_attempted: false,
            active_turn_id: None,
            active_tool_batch_id: None,
            interactions: BTreeMap::new(),
            parked_tool_batch: None,
            tool_batches: BTreeMap::new(),
            completed_tool_batches: BTreeMap::new(),
            notify_on_terminal: Vec::new(),
            running_commands_question: None,
        };
        let interaction_id = harness::InteractionId::new("interaction_1");
        run.interactions.insert(
            interaction_id.clone(),
            harness::InteractionRecord {
                request: harness::InteractionRequest {
                    interaction_id: interaction_id.clone(),
                    run_id,
                    kind: harness::InteractionKind::Approval,
                    fields: Vec::new(),
                    subject: harness::InteractionSubject::McpToolCall {
                        server_id: "echo".into(),
                        server_label: "echo".into(),
                        tool_name: "hello".into(),
                        arguments_ref: BlobRef::from_bytes(b"{}"),
                    },
                    continuation: harness::InteractionContinuation::ProviderMcp {
                        provider_request_id: "mcpr_1".into(),
                    },
                },
                requested_at_ms: 1,
                status: harness::InteractionStatus::Open,
                values: Default::default(),
                note: None,
                responded_by: None,
            },
        );
        state.runs.active = Some(run);
        (state, interaction_id)
    }

    #[test]
    fn activity_waits_only_while_the_run_is_parked_on_an_interaction() {
        let (mut state, _) = state_with_mcp_approval();
        // Requested but deferred behind work the same turn still has to do.
        assert_eq!(session_activity(&state), api::SessionActivity::Working);
        state.runs.active.as_mut().unwrap().status = RunStatus::Parked;
        assert_eq!(session_activity(&state), api::SessionActivity::Waiting);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_detail_shows_only_current_mcp_approvals_when_the_event_page_is_incomplete() {
        let (mut state, interaction_id) = state_with_mcp_approval();
        let run_id = RunId::new(1);
        let event = |seq, event| CoreAgentEntry {
            position: SessionPosition {
                seq: EventSeq::new(seq),
            },
            observed_at_ms: seq,
            joins: CoreAgentJoins::default(),
            event,
        };
        let request = state.runs.active.as_ref().unwrap().interactions[&interaction_id]
            .request
            .clone();
        let events = [event(
            1,
            CoreAgentEvent::Interaction(harness::InteractionEvent::Requested {
                interaction: request,
            }),
        )];
        state.reduced_to = Some(events[0].position.clone());
        let blobs = InMemoryBlobStore::new();
        blobs.insert_text("{}").await;
        let projector = CoreAgentProjector::new(&blobs);
        let source = RunSource::Input { input: Vec::new() };
        let read_run = |state, entries| {
            projector.project_run_with_metadata(ProjectRun {
                state,
                entries,
                run_id,
                status: ApiRunStatus::Running,
                output: None,
                source: &source,
                started_at_ms: Some(1),
                finished_at_ms: None,
                usage: None,
                failure: None,
                earlier_events_omitted: true,
            })
        };

        let open = read_run(&state, &[])
            .await
            .expect("read run with open approval");
        let [approval] = open.pending_interactions.as_slice() else {
            panic!("an open approval must be visible even when its event is omitted");
        };
        assert_eq!(approval.interaction_id, interaction_id.as_str());
        assert!(approval.blocking);

        let mut settled = state.clone();
        harness::apply_event(
            &mut settled,
            &event(
                2,
                CoreAgentEvent::Interaction(harness::InteractionEvent::Responded {
                    interaction_id,
                    run_id,
                    action: harness::InteractionAction::Accept,
                    values: Default::default(),
                    note: None,
                    responded_by: None,
                }),
            ),
        )
        .expect("apply response outside run page");
        let settled = read_run(&settled, &events)
            .await
            .expect("read run after approval");
        assert!(settled.pending_interactions.is_empty());
    }

    #[test]
    fn session_lifecycle_status_names_the_three_states() {
        let mut state = CoreAgentState::new();
        assert_eq!(
            session_lifecycle_status(&state),
            api::SessionLifecycleStatus::New
        );
        state.lifecycle.status = CoreAgentStatus::Open;
        assert_eq!(
            session_lifecycle_status(&state),
            api::SessionLifecycleStatus::Open
        );
        state.lifecycle.status = CoreAgentStatus::Closed;
        assert_eq!(
            session_lifecycle_status(&state),
            api::SessionLifecycleStatus::Closed
        );
        assert_eq!(session_activity(&state), api::SessionActivity::Idle);
    }
}
