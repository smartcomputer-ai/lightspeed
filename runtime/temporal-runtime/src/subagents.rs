//! Hosted sub-agent delegation service: the activities behind
//! `SubagentExecutionWorkflow`. Prepare validates the pinned grant, reserves
//! the root-scoped tree slot by creating the child session row, creates the
//! child from the pinned profile, and starts its run with a notify intent
//! back to the execution. Each assignment has its own reply. Reusable child
//! sessions retain their conversation after the assignment ends.

use std::sync::Arc;

use api::{
    AgentApiError, AgentApiService, AgentProfile, InputItem, ProfileId, SessionCloseParams,
    SessionEnvironment, SessionProfile, SessionReadParams,
};
use async_trait::async_trait;
use harness::{
    BlobRef, PromiseResolution, RunStatus, RunTerminalNotifyIntent, SessionId, SubmissionId,
    media::MediaDescriptor,
    storage::{
        BlobGraphStore, BlobStore, CreateSession, DisplayNameSource, SessionEngine, SessionOrigin,
        SessionOriginKind, SessionOriginLimit, SessionRecord, SessionStore, SessionStoreError,
        SubagentOriginAgent,
    },
};
use profiles::{NewSessionConfig, SessionConfigStore as _};
use temporal_workflow::{
    SubagentChildRef, SubagentLivenessActivityResult, SubagentPrepareActivityResult,
    SubagentTerminal, SubagentWaitPolicy, WorkflowToolStartArgs,
    subagent_child_session_id as child_session_id,
};
use tools::{
    attachments::{Attachment, linked_attachments},
    concurrency::{AwaitArgs, AwaitModeArg},
    subagents::{
        AgentCallArgs, SubagentExecutionContext, SubagentResultEnvelope, SubagentResultStatus,
        SubagentToolKind,
    },
};

use crate::gateway::GatewayAgentApi;

const MAX_SUBAGENT_OUTPUT_BYTES: usize = 512 * 1024;

/// The child-side operations the service needs from the hosted API. A
/// trait so the service can be exercised against a counting fake.
#[async_trait]
pub trait SubagentChildRuntime: Send + Sync {
    async fn send_message(
        &self,
        request: &harness::ToolInvocationCallRequest,
        to: &str,
        text: &str,
    ) -> Result<tools::agent_message::AgentMessageOutput, AgentApiError>;

    async fn read_profile(&self, profile_id: ProfileId) -> Result<AgentProfile, AgentApiError>;

    /// The configuration that a child starts with. An error of the caller means that the profile
    /// cannot be used.
    async fn new_config(
        &self,
        profile: SessionProfile,
        environment: Option<SessionEnvironment>,
    ) -> Result<NewSessionConfig, AgentApiError>;

    /// Creates the child with its configuration, unless it exists.
    async fn reserve_assignment(
        &self,
        execution_id: &str,
        child: CreateSession,
        engine: SessionEngine,
        existing: bool,
        config: Option<NewSessionConfig>,
    ) -> Result<SessionRecord, SessionStoreError>;

    /// Opens a child with the configuration that it was reserved with.
    async fn start_session(&self, session_id: &SessionId) -> Result<(), AgentApiError>;

    async fn start_external_session(
        &self,
        session_id: &SessionId,
        target: &harness::SubagentExternalConfig,
        working_directory: Option<&str>,
    ) -> Result<(), AgentApiError>;

    async fn cancel_submission(
        &self,
        session_id: &SessionId,
        submission_id: &SubmissionId,
    ) -> Result<(), AgentApiError>;

    async fn start_run(
        &self,
        session_id: &SessionId,
        input: Vec<InputItem>,
        submission_id: SubmissionId,
        notify_on_terminal: Vec<RunTerminalNotifyIntent>,
    ) -> Result<String, AgentApiError>;

    async fn close_session(&self, session_id: &SessionId, force: bool)
    -> Result<(), AgentApiError>;

    /// How the session's workflow stopped, or `None` while it runs.
    async fn stopped_reason(&self, session_id: &SessionId)
    -> Result<Option<String>, AgentApiError>;

    /// The media the child's session holds in its active context: what the
    /// child was shown and may therefore hand up by handle.
    async fn session_media(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<MediaDescriptor>, AgentApiError>;
}

/// A deleted profile can stay listed in a grant, so a missing one is the ordinary
/// rejected delegation `prepare` turns it into, not an outage to retry. One that cannot
/// be read counts as missing, as in the catalog.
fn profile_read_error(error: profiles::ProfileError) -> AgentApiError {
    match error {
        profiles::ProfileError::NotFound { profile_id } => {
            AgentApiError::not_found(format!("agent profile not found: {profile_id}"))
        }
        error @ profiles::ProfileError::Unreadable { .. } => {
            AgentApiError::not_found(error.to_string())
        }
        error => AgentApiError::internal(error.to_string()),
    }
}

#[derive(Clone)]
pub struct AgentApiSubagentRuntime {
    api: Arc<GatewayAgentApi>,
}

impl AgentApiSubagentRuntime {
    pub fn new(api: Arc<GatewayAgentApi>) -> Self {
        Self { api }
    }
}

#[async_trait]
impl SubagentChildRuntime for AgentApiSubagentRuntime {
    async fn send_message(
        &self,
        request: &harness::ToolInvocationCallRequest,
        to: &str,
        text: &str,
    ) -> Result<tools::agent_message::AgentMessageOutput, AgentApiError> {
        self.api.send_agent_message(request, to, text).await
    }

    async fn read_profile(&self, profile_id: ProfileId) -> Result<AgentProfile, AgentApiError> {
        use profiles::ProfileStore as _;
        self.api
            .store()
            .read_agent_profile(&profile_id)
            .await
            .map_err(profile_read_error)
    }

    async fn new_config(
        &self,
        profile: SessionProfile,
        environment: Option<SessionEnvironment>,
    ) -> Result<NewSessionConfig, AgentApiError> {
        self.api
            .new_session_config(Some(profile), None, environment)
            .await
    }

    async fn reserve_assignment(
        &self,
        execution_id: &str,
        child: CreateSession,
        engine: SessionEngine,
        existing: bool,
        config: Option<NewSessionConfig>,
    ) -> Result<SessionRecord, SessionStoreError> {
        self.api
            .store()
            .reserve_subagent_assignment_with_config(
                execution_id,
                &temporal_workflow::subagent_submission_id(execution_id),
                child,
                engine,
                existing,
                config,
            )
            .await
    }

    async fn start_session(&self, session_id: &SessionId) -> Result<(), AgentApiError> {
        let authority = self.api.delegated_session_authority(session_id).await?;
        crate::gateway::service::authorization::with_controller_authority(authority, async {
            self.api.start_session_for_subagent(session_id).await
        })
        .await
    }

    async fn start_external_session(
        &self,
        session_id: &SessionId,
        target: &harness::SubagentExternalConfig,
        working_directory: Option<&str>,
    ) -> Result<(), AgentApiError> {
        let authority = self.api.delegated_session_authority(session_id).await?;
        crate::gateway::service::authorization::with_controller_authority(authority, async {
            self.api
                .start_external_session_for_subagent(session_id, target, working_directory)
                .await
        })
        .await
    }

    async fn cancel_submission(
        &self,
        session_id: &SessionId,
        submission_id: &SubmissionId,
    ) -> Result<(), AgentApiError> {
        let authority = self.api.delegated_session_authority(session_id).await?;
        crate::gateway::service::authorization::with_controller_authority(authority, async {
            self.api
                .cancel_subagent_submission(session_id, submission_id)
                .await
        })
        .await
    }

    async fn start_run(
        &self,
        session_id: &SessionId,
        input: Vec<InputItem>,
        submission_id: SubmissionId,
        notify_on_terminal: Vec<RunTerminalNotifyIntent>,
    ) -> Result<String, AgentApiError> {
        let authority = self.api.delegated_session_authority(session_id).await?;
        crate::gateway::service::authorization::with_controller_authority(authority, async {
            self.api
                .start_run_for_subagent(session_id, input, submission_id, notify_on_terminal)
                .await
        })
        .await
    }

    async fn close_session(
        &self,
        session_id: &SessionId,
        force: bool,
    ) -> Result<(), AgentApiError> {
        let authority = self.api.delegated_session_authority(session_id).await?;
        crate::gateway::service::authorization::with_controller_authority(authority, async {
            self.api
                .close_session(SessionCloseParams {
                    session_id: session_id.as_str().to_owned(),
                    force,
                })
                .await
                .map(|_| ())
        })
        .await
    }

    async fn stopped_reason(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<String>, AgentApiError> {
        Ok(self
            .api
            .execution_liveness(session_id)
            .await?
            .stopped_description())
    }

    async fn session_media(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<MediaDescriptor>, AgentApiError> {
        let authority = self.api.delegated_session_authority(session_id).await?;
        crate::gateway::service::authorization::with_controller_authority(authority, async {
            let session = self
                .api
                .read_session(SessionReadParams {
                    session_id: session_id.as_str().to_owned(),
                    run_limit: Some(1),
                })
                .await?
                .session;
            Ok(session
                .active_context
                .entries
                .iter()
                .filter(|entry| entry.content.media_handle.is_some())
                .filter_map(|entry| {
                    let content_ref = BlobRef::parse(entry.content.blob_ref.clone()).ok()?;
                    MediaDescriptor::new(
                        content_ref,
                        entry.content.mime.as_deref()?,
                        harness::media::media_preview_name(entry.preview.as_deref()).as_deref(),
                    )
                })
                .collect())
        })
        .await
    }
}

#[derive(Clone)]
pub struct SubagentService {
    sessions: Arc<dyn SessionStore>,
    blobs: Arc<dyn BlobStore>,
    blob_graph: Option<Arc<dyn BlobGraphStore>>,
    pub(crate) runtime: Arc<dyn SubagentChildRuntime>,
    wait: SubagentWaitPolicy,
}

impl SubagentService {
    pub fn new(
        sessions: Arc<dyn SessionStore>,
        blobs: Arc<dyn BlobStore>,
        runtime: Arc<dyn SubagentChildRuntime>,
    ) -> Self {
        Self {
            sessions,
            blobs,
            blob_graph: None,
            runtime,
            wait: SubagentWaitPolicy::default(),
        }
    }

    /// Retain handed-off attachments through the result envelope until the
    /// receiving session records its own attachment and context references.
    pub fn with_blob_graph(mut self, blob_graph: Option<Arc<dyn BlobGraphStore>>) -> Self {
        self.blob_graph = blob_graph;
        self
    }

    pub fn with_wait_policy(mut self, wait: SubagentWaitPolicy) -> Self {
        self.wait = wait;
        self
    }

    /// Step A of the execution. Every expected failure (limit, unlisted
    /// agent, missing profile) is `Rejected` so the parent's `reply`
    /// promise fails cleanly; what comes back as an error fails the execution,
    /// at once when it cannot be healed and otherwise once retries run out.
    pub async fn prepare(
        &self,
        start: WorkflowToolStartArgs,
        now_ms: u64,
    ) -> Result<SubagentPrepareActivityResult, AgentApiError> {
        let invocation = &start.invocation;
        let expected_holder =
            temporal_workflow::compose_workflow_id(start.universe_id, &invocation.session_id);
        if start.execution_id.is_empty()
            || start.universe_id != invocation.session_universe_id
            || start.holder_workflow_id != expected_holder
        {
            return Err(AgentApiError::invalid_request(
                "subagent workflow-tool start identity is invalid",
            ));
        }
        let Some(reply_promise_id) = invocation
            .completion_promises
            .as_ref()
            .and_then(|promises| promises.get(harness::REPLY_COMPLETION_KEY))
        else {
            return Err(AgentApiError::invalid_request(
                "subagent invocation is missing its reply completion promise",
            ));
        };
        if SubagentToolKind::from_binding(
            invocation.workflow_tool_id.as_str(),
            invocation.semantic_type.as_str(),
        )
        .is_none()
        {
            return Err(AgentApiError::invalid_request(format!(
                "unsupported subagent workflow tool {} ({})",
                invocation.workflow_tool_id, invocation.semantic_type
            )));
        }
        let args: AgentCallArgs = self.read_json(&invocation.arguments_ref).await?;
        if let Err(error) = args.validate() {
            return self.rejected(error.to_string()).await;
        }
        let context_ref = invocation.execution_context_ref.as_ref().ok_or_else(|| {
            AgentApiError::invalid_request("subagent invocation is missing its execution context")
        })?;
        let context: SubagentExecutionContext = self.read_json(context_ref).await?;
        if context.parent_session_id != invocation.session_id.as_str()
            || context.parent_run_id != invocation.run_id.as_u64()
        {
            return Err(AgentApiError::rejected(
                "delegation parent does not match admitted invocation",
            ));
        }
        if context.version != SubagentExecutionContext::VERSION {
            return Err(AgentApiError::invalid_request(format!(
                "unsupported subagent execution context version {}",
                context.version
            )));
        }
        if args.child_session_id != context.child_session_id
            || args
                .agent
                .as_ref()
                .is_some_and(|name| context.external.is_some() || name != &context.agent_profile_id)
            || args.environment_agent.as_ref().is_some_and(|name| {
                context.external.as_ref().map(|target| &target.agent_id) != Some(name)
            })
            || context
                .external
                .as_ref()
                .is_some_and(|target| target.agent_id != context.agent_profile_id)
        {
            return self
                .rejected(format!(
                    "target does not match the admitted agent {}",
                    context.agent_profile_id
                ))
                .await;
        }
        let parent_session_id = SessionId::try_new(context.parent_session_id.clone())
            .map_err(|error| AgentApiError::internal(format!("invalid parent id: {error}")))?;
        let parent = self
            .sessions
            .load_session(&parent_session_id)
            .await
            .map_err(api_projection::map_session_store_error)?
            .ok_or_else(|| {
                AgentApiError::not_found(format!("parent session not found: {parent_session_id}"))
            })?;
        let (root_session_id, depth, limits) = match parent.origin.as_ref() {
            Some(origin) => (
                origin.root_session_id.clone(),
                origin.depth.saturating_add(1),
                context.grant_limits.attenuated_by(origin.limits),
            ),
            None => (parent_session_id.clone(), 1, context.grant_limits),
        };
        let delegate = &context.agent_profile_id;
        let existing = args.child_session_id.is_some();
        let child_session_id = match args.child_session_id.as_ref() {
            Some(id) => SessionId::try_new(id.clone())
                .map_err(|e| AgentApiError::invalid_request(e.to_string()))?,
            None => child_session_id(&start.execution_id),
        };
        let prior = self
            .sessions
            .load_session(&child_session_id)
            .await
            .map_err(api_projection::map_session_store_error)?;
        let engine = if context.external.is_some() {
            SessionEngine::External
        } else {
            SessionEngine::Core
        };
        if let Some(prior) = &prior {
            let matches = prior.engine == engine
                && prior.origin.as_ref().is_some_and(|origin| {
                    origin.parent_session_id == parent_session_id
                        && (existing || origin.invocation_id == invocation.invocation_id.as_str())
                        && match (&origin.agent, &context.external) {
                            (SubagentOriginAgent::Profile { profile_id, .. }, None) => {
                                profile_id == delegate
                            }
                            (SubagentOriginAgent::External { external }, Some(requested)) => {
                                external == requested
                            }
                            _ => false,
                        }
                });
            if !matches {
                return self
                    .rejected(
                        "child binding differs from the parent's current delegate grant".to_owned(),
                    )
                    .await;
            }
            // Do not reserve (and potentially rename) a child still opening.
            if existing && prior.head.is_none() {
                return Err(AgentApiError::operation_pending(
                    "child session is still opening",
                ));
            }
        } else if existing {
            return self
                .rejected("child is not an owned delegate".to_owned())
                .await;
        }
        // A retry can arrive after its child was opened and the source profile
        // edited or deleted. The existing session already has its configuration.
        let open_child = !existing && prior.as_ref().is_none_or(|record| record.head.is_none());
        let profile = if open_child && context.external.is_none() {
            let id = match ProfileId::try_new(delegate.clone()) {
                Ok(id) => id,
                Err(error) => {
                    return self
                        .rejected(format!("invalid profile id {delegate}: {error}"))
                        .await;
                }
            };
            match self.runtime.read_profile(id).await {
                Ok(profile) => Some(profile),
                Err(error) if is_not_found(&error) => {
                    return self
                        .rejected(format!("agent profile does not exist: {delegate}"))
                        .await;
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let pin = if let Some(external) = &context.external {
            SubagentOriginAgent::External {
                external: external.clone(),
            }
        } else if let Some(profile) = &profile {
            SubagentOriginAgent::Profile {
                profile_id: delegate.clone(),
                profile_revision: profile.revision,
            }
        } else if let Some(stored) = prior.and_then(|record| record.origin) {
            stored.agent
        } else {
            return Err(AgentApiError::internal("missing child profile pin"));
        };
        let origin = SessionOrigin {
            kind: SessionOriginKind::Subagent,
            parent_session_id: parent_session_id.clone(),
            parent_run_id: context.parent_run_id,
            root_session_id,
            depth,
            invocation_id: invocation.invocation_id.as_str().to_owned(),
            agent: pin,
            limits,
        };
        // A missing label on reuse preserves both the name and its provenance.
        // Reservation applies an explicit label once, even on activity retries.
        let (display_name, display_name_source) = match args.label {
            Some(label) => (Some(label), Some(DisplayNameSource::Agent)),
            None if existing => (None, None),
            None => (
                Some(
                    profile
                        .as_ref()
                        .and_then(|p| p.display_name.clone())
                        .unwrap_or_else(|| delegate.clone()),
                ),
                Some(DisplayNameSource::System),
            ),
        };
        let create = CreateSession {
            session_id: child_session_id.clone(),
            display_name,
            display_name_source,
            metadata: parent.metadata.clone(),
            origin: Some(origin.clone()),
            delete_after_close_ms: None,
            created_at_ms: now_ms,
        };
        // The child stays on the revision that is pinned on its origin.
        let config = match &profile {
            Some(profile) => {
                let source = SessionProfile {
                    profile_id: profile.profile_id.clone(),
                    revision: Some(profile.revision),
                    follow: false,
                };
                let environment =
                    inherited_environment(&profile.document, context.parent_environment.as_ref());
                match self.runtime.new_config(source, environment).await {
                    Ok(config) => Some(config),
                    // A profile that cannot be used (a missing server, ...) is a rejected
                    // delegation the parent must see, not an activity retry.
                    Err(error) if is_caller_error(&error) => {
                        return self
                            .rejected(format!("agent {delegate} could not be started: {error}"))
                            .await;
                    }
                    Err(error) => return Err(error),
                }
            }
            None => None,
        };
        let submission_id = temporal_workflow::subagent_submission_id(&start.execution_id);
        match self
            .runtime
            .reserve_assignment(&start.execution_id, create, engine, existing, config)
            .await
        {
            Ok(record) => {
                if !record.origin.as_ref().is_some_and(|stored| {
                    stored.parent_session_id == parent_session_id
                        && stored.agent == origin.agent
                        && record.engine == engine
                }) {
                    return self
                        .rejected(
                            "child binding differs from the parent's current delegate grant"
                                .to_owned(),
                        )
                        .await;
                }
            }
            Err(SessionStoreError::SubagentAssignmentConflict { .. }) => {
                return self
                    .rejected(format!("assignment cannot target child {child_session_id}"))
                    .await;
            }
            // A full tree refuses and tells the model what to do. Queueing could
            // deadlock a child waiting for a slot its own parent holds.
            Err(SessionStoreError::OriginLimitExceeded {
                limit: SessionOriginLimit::MaxConcurrent,
                max,
                ..
            }) => {
                return self
                    .rejected(format!(
                        "{max} sub-agents are already running in this session's tree \
                         (maxConcurrent {max}). Await one of them, then try again."
                    ))
                    .await;
            }
            Err(error @ SessionStoreError::OriginLimitExceeded { .. }) => {
                return self.rejected(error.to_string()).await;
            }
            Err(error) => return Err(api_projection::map_session_store_error(error)),
        }
        let opened = if !open_child {
            Ok(())
        } else if let Some(target) = &context.external {
            self.runtime
                .start_external_session(
                    &child_session_id,
                    target,
                    context
                        .parent_environment
                        .as_ref()
                        .filter(|parent| parent.environment_id == target.environment_id)
                        .and_then(|parent| parent.directory.as_deref()),
                )
                .await
        } else {
            self.runtime.start_session(&child_session_id).await
        };
        if let Err(error) = opened {
            if is_caller_error(&error) {
                self.close_best_effort(child_session_id.as_str()).await;
                return self
                    .rejected(format!("agent {delegate} could not be started: {error}"))
                    .await;
            }
            return Err(error);
        }
        // A brief the child refuses, such as one over its model's window, is the
        // same rejected delegation: no retry changes the answer.
        let run_id = match self
            .runtime
            .start_run(
                &child_session_id,
                vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: args.input,
                }],
                submission_id,
                vec![RunTerminalNotifyIntent {
                    holder_workflow_id: temporal_workflow::compose_workflow_tool_execution_id(
                        start.universe_id,
                        &start.execution_id,
                    ),
                    token: reply_promise_id.as_str().to_owned(),
                }],
            )
            .await
        {
            Ok(run_id) => run_id,
            Err(error) if is_caller_error(&error) => {
                return self
                    .rejected(format!("agent {delegate} could not be started: {error}"))
                    .await;
            }
            Err(error) => return Err(error),
        };
        if self
            .sessions
            .subagent_assignment_child(&start.execution_id)
            .await
            .map_err(api_projection::map_session_store_error)?
            .is_none()
        {
            // Cancellation can win after reservation but before start_run returns.
            self.runtime
                .cancel_submission(
                    &child_session_id,
                    &temporal_workflow::subagent_submission_id(&start.execution_id),
                )
                .await?;
            return self
                .rejected("assignment ended during run admission".to_owned())
                .await;
        }
        let run_id = parse_api_run_id(&run_id)?;
        Ok(SubagentPrepareActivityResult::Prepared {
            child: SubagentChildRef {
                session_id: child_session_id.as_str().to_owned(),
                run_id,
                agent_profile_id: delegate.clone(),
            },
            run_timeout_ms: limits.run_timeout_ms,
            wait: self.wait,
        })
    }

    /// Resolve only attachments mentioned by the child. Media retains its
    /// active-context admission; file versions come from recorded completions,
    /// including metadata handed up by earlier children.
    async fn linked_attachments(
        &self,
        session_id: &str,
        text: &str,
    ) -> Result<Vec<Attachment>, AgentApiError> {
        let session_id = SessionId::try_new(session_id.to_owned())
            .map_err(|error| AgentApiError::internal(error.to_string()))?;
        let mut available = Vec::new();
        if text.contains("media:") {
            available.extend(
                self.runtime
                    .session_media(&session_id)
                    .await?
                    .into_iter()
                    .map(Attachment::Media),
            );
        }
        if text.contains("file:") {
            let mut after = None;
            loop {
                let page = self
                    .sessions
                    .read_after(harness::storage::ReadSessionEvents {
                        session_id: session_id.clone(),
                        after,
                        limit: 256,
                    })
                    .await
                    .map_err(api_projection::map_session_store_error)?;
                for entry in page.entries {
                    if entry.event.kind != harness::event_kind::TOOL_CALL_COMPLETED {
                        continue;
                    }
                    let event = harness::CoreAgentCodec
                        .decode_event(&entry.event)
                        .map_err(|error| AgentApiError::internal(error.to_string()))?;
                    if let harness::CoreAgentEvent::Tool(harness::ToolEvent::CallCompleted {
                        result,
                        ..
                    }) = event
                    {
                        available.extend(
                            result
                                .attachments
                                .into_iter()
                                .filter(|item| matches!(item, Attachment::File(_)))
                                .filter(|item| text.contains(item.handle())),
                        );
                    }
                }
                if page.complete {
                    break;
                }
                let next = page
                    .next_after
                    .filter(|next| after.is_none_or(|after| *next > after))
                    .ok_or_else(|| {
                        AgentApiError::internal("attachment history cursor did not advance")
                    })?;
                after = Some(next);
            }
        }
        Ok(linked_attachments(text, available))
    }

    /// Resolve the assignment's reply.
    pub async fn resolve(
        &self,
        child: SubagentChildRef,
        terminal: SubagentTerminal,
    ) -> Result<PromiseResolution, AgentApiError> {
        let (status, output, error, attachments) = match terminal {
            SubagentTerminal::Run {
                status,
                output,
                failure_message_ref,
            } => {
                let output = match output.as_ref() {
                    Some(output) => {
                        api_projection::project_content_text(self.blobs.as_ref(), output)
                            .await?
                            .map(|text| truncate_utf8(text, MAX_SUBAGENT_OUTPUT_BYTES))
                    }
                    None => None,
                };
                // Unknown handles remain text; only recorded attachments travel.
                let attachments = match output.as_deref() {
                    Some(text) if status == RunStatus::Completed => {
                        self.linked_attachments(&child.session_id, text).await?
                    }
                    _ => Vec::new(),
                };
                let failure = match failure_message_ref.as_ref() {
                    Some(failure_ref) => Some(self.read_text(failure_ref).await?),
                    None => None,
                };
                match status {
                    RunStatus::Completed => {
                        (SubagentResultStatus::Completed, output, None, attachments)
                    }
                    RunStatus::Cancelled => (
                        SubagentResultStatus::Cancelled,
                        output,
                        Some("sub-agent run was cancelled".to_owned()),
                        Vec::new(),
                    ),
                    RunStatus::Failed
                    | RunStatus::Running
                    | RunStatus::Parked
                    | RunStatus::Cancelling => (
                        SubagentResultStatus::Failed,
                        output,
                        Some(failure.unwrap_or_else(|| "sub-agent run failed".to_owned())),
                        Vec::new(),
                    ),
                }
            }
            SubagentTerminal::Deadline => (
                SubagentResultStatus::Deadline,
                None,
                Some("sub-agent run exceeded the grant deadline".to_owned()),
                Vec::new(),
            ),
            SubagentTerminal::SessionStopped { reason } => (
                SubagentResultStatus::Failed,
                None,
                Some(format!(
                    "the sub-agent's session stopped before its run finished: {reason}"
                )),
                Vec::new(),
            ),
        };
        let envelope = SubagentResultEnvelope {
            agent: child.agent_profile_id.clone(),
            session_id: child.session_id.clone(),
            run_id: Some(format!("run_{}", child.run_id)),
            status,
            output,
            error,
            attachments,
        };
        let payload_ref = self
            .blobs
            .put_bytes(serde_json::to_vec(&envelope).map_err(|error| {
                AgentApiError::internal(format!("encode subagent result: {error}"))
            })?)
            .await
            .map_err(|error| AgentApiError::internal(error.to_string()))?;
        harness::storage::record_contains_edges(
            self.blob_graph.as_deref(),
            &payload_ref,
            envelope
                .attachments
                .iter()
                .map(|attachment| attachment.content_ref().clone()),
        )
        .await
        .map_err(|error| AgentApiError::internal(error.to_string()))?;
        Ok(match status {
            SubagentResultStatus::Completed => PromiseResolution::Resolved {
                payload_ref: Some(payload_ref),
                summary: None,
            },
            SubagentResultStatus::Failed
            | SubagentResultStatus::Cancelled
            | SubagentResultStatus::Deadline => PromiseResolution::Failed {
                error_ref: Some(payload_ref),
                summary: None,
            },
        })
    }

    pub async fn finish_assignment(
        &self,
        execution_id: &str,
        parent_session_id: &SessionId,
        cancel: bool,
    ) -> Result<(), AgentApiError> {
        let child = self
            .sessions
            .release_subagent_assignment(execution_id, parent_session_id)
            .await
            .map_err(api_projection::map_session_store_error)?;
        if cancel && let Some(child) = child {
            // A fresh prepare can fail before the workflow opens. Retire only
            // that reservation; a follow-up never owns the child's lifecycle.
            let Some(record) = self
                .sessions
                .load_session(&child)
                .await
                .map_err(api_projection::map_session_store_error)?
            else {
                return Ok(());
            };
            if child == child_session_id(execution_id) && record.head.is_none() {
                return self.close(child.as_str()).await;
            }
            let cancelled = self
                .runtime
                .cancel_submission(
                    &child,
                    &temporal_workflow::subagent_submission_id(execution_id),
                )
                .await;
            if let Err(error) = cancelled {
                if matches!(
                    error.kind,
                    api::AgentApiErrorKind::NotFound | api::AgentApiErrorKind::Forbidden
                ) && self
                    .sessions
                    .load_session(&child)
                    .await
                    .map_err(api_projection::map_session_store_error)?
                    .is_none()
                {
                    return Ok(());
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// A child can commit its terminal and lose the notification, then keep
    /// running other assignments or stop. Prefer that commit in either case.
    pub async fn liveness(
        &self,
        session_id: &str,
        run_id: Option<u64>,
    ) -> Result<SubagentLivenessActivityResult, AgentApiError> {
        let session_id = SessionId::try_new(session_id.to_owned())
            .map_err(|error| AgentApiError::internal(format!("invalid child id: {error}")))?;
        // Sample the workflow first so a terminal committed just before it
        // stopped isn't mistaken for a lost run. A durable result wins even
        // when Temporal couldn't answer the liveness query.
        let stopped = self.runtime.stopped_reason(&session_id).await;
        if let Some(run_id) = run_id
            && let Some(terminal) = self.assigned_terminal(&session_id, run_id).await?
        {
            return Ok(SubagentLivenessActivityResult::Finished { terminal });
        }
        Ok(match stopped? {
            Some(reason) => SubagentLivenessActivityResult::Stopped { reason },
            None => SubagentLivenessActivityResult::Running,
        })
    }

    async fn assigned_terminal(
        &self,
        session_id: &SessionId,
        run_id: u64,
    ) -> Result<Option<SubagentTerminal>, AgentApiError> {
        use harness::{
            CoreAgentEvent, RunEvent, event_kind as core,
            external::{ExternalCodec, ExternalEvent, kind as external},
            storage::ReadRunRecordEntries,
        };

        // The indexed range is [before - limit, before).
        let before = run_id
            .checked_add(1)
            .ok_or_else(|| AgentApiError::internal("child run ID overflow"))?;
        let entries = match self
            .sessions
            .read_run_record_entries(ReadRunRecordEntries {
                session_id: session_id.clone(),
                before: harness::RunId::new(before),
                limit: 1,
            })
            .await
        {
            Ok(entries) => entries,
            Err(SessionStoreError::SessionNotFound { .. }) => return Ok(None),
            Err(error) => return Err(api_projection::map_session_store_error(error)),
        };

        // Mirror the two workflows' terminal emissions. In particular, external
        // failures have an inline reason but no failure message blob.
        for entry in entries.iter().rev() {
            let (id, status, output, failure_message_ref) = match entry.event.kind.as_str() {
                core::RUN_COMPLETED
                | core::RUN_FAILED
                | core::RUN_CANCELLED
                | core::RUN_FORCE_CANCELLED
                | core::RUN_QUEUED_CANCELLED => {
                    let CoreAgentEvent::Run(event) =
                        api_projection::decode_stored_entry(&harness::CoreAgentCodec, entry)?.event
                    else {
                        continue;
                    };
                    match event {
                        RunEvent::Completed { run_id, output } => {
                            (run_id.as_u64(), RunStatus::Completed, output, None)
                        }
                        RunEvent::Failed { run_id, failure } => (
                            run_id.as_u64(),
                            RunStatus::Failed,
                            None,
                            failure.message_ref,
                        ),
                        RunEvent::Cancelled { run_id }
                        | RunEvent::ForceCancelled { run_id }
                        | RunEvent::QueuedCancelled { run_id, .. } => {
                            (run_id.as_u64(), RunStatus::Cancelled, None, None)
                        }
                        _ => continue,
                    }
                }
                external::RUN_COMPLETED
                | external::RUN_FAILED
                | external::RUN_INTERRUPTED
                | external::RUN_CANCELLED => {
                    match ExternalCodec.decode_event(&entry.event).map_err(|error| {
                        AgentApiError::internal(format!("decode external child terminal: {error}"))
                    })? {
                        ExternalEvent::RunCompleted {
                            run_id, output_ref, ..
                        } => (
                            run_id,
                            RunStatus::Completed,
                            output_ref.map(harness::ContentRef::text),
                            None,
                        ),
                        ExternalEvent::RunFailed { run_id, .. }
                        | ExternalEvent::RunInterrupted { run_id, .. } => {
                            (run_id, RunStatus::Failed, None, None)
                        }
                        ExternalEvent::RunCancelled { run_id } => {
                            (run_id, RunStatus::Cancelled, None, None)
                        }
                        _ => continue,
                    }
                }
                _ => continue,
            };
            if id == run_id {
                return Ok(Some(SubagentTerminal::Run {
                    status,
                    output,
                    failure_message_ref,
                }));
            }
        }
        Ok(None)
    }

    /// Retire the child. Force close may discard a reservation that never
    /// opened. Its bootstrap can only append to an existing delegated row.
    async fn close(&self, session_id: &str) -> Result<(), AgentApiError> {
        let session_id = SessionId::try_new(session_id.to_owned())
            .map_err(|error| AgentApiError::internal(format!("invalid child id: {error}")))?;
        close_child(self.sessions.as_ref(), self.runtime.as_ref(), &session_id).await
    }

    /// For a path whose own answer matters more than the cleanup. What stays open
    /// holds a delegation slot until an operator closes it, so it must be seen.
    async fn close_best_effort(&self, session_id: &str) {
        if let Err(error) = self.close(session_id).await {
            tracing::warn!(session_id, %error, "could not close a sub-agent child");
        }
    }

    async fn rejected(
        &self,
        message: String,
    ) -> Result<SubagentPrepareActivityResult, AgentApiError> {
        let error_ref = self
            .blobs
            .put_bytes(
                serde_json::to_vec(&serde_json::json!({ "error": message }))
                    .map_err(|error| AgentApiError::internal(error.to_string()))?,
            )
            .await
            .map_err(|error| AgentApiError::internal(error.to_string()))?;
        Ok(SubagentPrepareActivityResult::Rejected { error_ref })
    }

    async fn read_json<T: serde::de::DeserializeOwned>(
        &self,
        blob_ref: &BlobRef,
    ) -> Result<T, AgentApiError> {
        let bytes = self
            .blobs
            .read_bytes(blob_ref)
            .await
            .map_err(|error| AgentApiError::internal(error.to_string()))?;
        serde_json::from_slice(&bytes)
            .map_err(|error| AgentApiError::invalid_request(format!("invalid JSON blob: {error}")))
    }

    /// Failure payloads may carry a JSON string or raw diagnostic text. Run
    /// output uses the content descriptor projection instead.
    async fn read_text(&self, blob_ref: &BlobRef) -> Result<String, AgentApiError> {
        let bytes = self
            .blobs
            .read_bytes(blob_ref)
            .await
            .map_err(|error| AgentApiError::internal(error.to_string()))?;
        let text = match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(serde_json::Value::String(text)) => text,
            Ok(value) => value.to_string(),
            Err(_) => String::from_utf8_lossy(&bytes).into_owned(),
        };
        Ok(truncate_utf8(text, MAX_SUBAGENT_OUTPUT_BYTES))
    }
}

/// Force-close a child and, through the same close path as a parent's
/// close, its own descendants. A child that is already gone or closed is
/// closed.
async fn close_child(
    sessions: &dyn SessionStore,
    runtime: &dyn SubagentChildRuntime,
    session_id: &SessionId,
) -> Result<(), AgentApiError> {
    match runtime.close_session(session_id, true).await {
        Ok(()) => Ok(()),
        Err(error) if is_not_found(&error) || is_already_closed(&error) => Ok(()),
        // Delegated authority is refused for a row that is gone, as well as
        // for one this caller may not touch.
        Err(error) if matches!(error.kind, api::AgentApiErrorKind::Forbidden) => {
            match sessions
                .load_session(session_id)
                .await
                .map_err(api_projection::map_session_store_error)?
            {
                Some(_) => Err(error),
                None => Ok(()),
            }
        }
        Err(error) => Err(error),
    }
}

/// What a parent's request to close one of its children came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnedChildClose {
    Closed,
    /// The session is missing or is not a direct child of the caller.
    NotOwnedChild,
    /// An assignment on the child still holds its slot; closing would end
    /// work the parent is still waiting for.
    AssignmentOutstanding,
}

/// Close a direct child the parent no longer needs. The same ownership test
/// as a follow-up assignment applies, except that an already closed child is
/// closed again, which finishes a sweep of its descendants an earlier close
/// left incomplete.
pub async fn close_owned_child(
    sessions: &dyn SessionStore,
    runtime: &dyn SubagentChildRuntime,
    parent_session_id: &SessionId,
    child_session_id: &SessionId,
) -> Result<OwnedChildClose, AgentApiError> {
    let Some(child) = sessions
        .load_session(child_session_id)
        .await
        .map_err(api_projection::map_session_store_error)?
        .filter(|child| {
            child
                .origin
                .as_ref()
                .is_some_and(|origin| &origin.parent_session_id == parent_session_id)
        })
    else {
        return Ok(OwnedChildClose::NotOwnedChild);
    };
    // A closed child's leftover slot no longer counts, so it never blocks.
    if child.lifecycle_status != harness::storage::SessionLifecycleStatus::Closed
        && sessions
            .child_has_active_assignment(child_session_id)
            .await
            .map_err(api_projection::map_session_store_error)?
    {
        return Ok(OwnedChildClose::AssignmentOutstanding);
    }
    close_child(sessions, runtime, child_session_id).await?;
    Ok(OwnedChildClose::Closed)
}

/// Generic `await` argument evaluation shared by the session tool runtime.
pub fn await_spec_from_args(
    args: AwaitArgs,
    now_ms: u64,
) -> Result<harness::AwaitSpec, AgentApiError> {
    let promise_ids = args
        .validated_promise_ids()
        .map_err(|error| AgentApiError::invalid_request(error.to_string()))?;
    Ok(harness::AwaitSpec {
        promise_ids,
        mode: match args.mode {
            AwaitModeArg::All => harness::AwaitMode::All,
            AwaitModeArg::Any => harness::AwaitMode::Any,
        },
        deadline_at_ms: args
            .timeout_ms
            .map(|timeout| now_ms.saturating_add(timeout)),
    })
}

fn parse_api_run_id(run_id: &str) -> Result<u64, AgentApiError> {
    run_id
        .strip_prefix("run_")
        .and_then(|rest| rest.parse::<u64>().ok())
        .ok_or_else(|| {
            AgentApiError::internal(format!(
                "subagent runtime returned malformed run id: {run_id}"
            ))
        })
}

fn truncate_utf8(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    text.push_str("\n…[truncated]");
    text
}

fn is_not_found(error: &AgentApiError) -> bool {
    matches!(error.kind, api::AgentApiErrorKind::NotFound)
}

/// Errors that describe the request rather than the runtime, a resource
/// the child's identity may not use included: surfaced to the parent as a
/// rejected delegation instead of retried.
fn is_caller_error(error: &AgentApiError) -> bool {
    matches!(
        error.kind,
        api::AgentApiErrorKind::NotFound
            | api::AgentApiErrorKind::InvalidRequest
            | api::AgentApiErrorKind::Rejected
            | api::AgentApiErrorKind::Conflict
            | api::AgentApiErrorKind::Forbidden
            | api::AgentApiErrorKind::SessionCapabilityUnavailable
            | api::AgentApiErrorKind::ModelDefaultUnset
            | api::AgentApiErrorKind::ModelNotAllowed
            | api::AgentApiErrorKind::InputTypeUnsupported
            | api::AgentApiErrorKind::SessionExecutionStopped
    )
}

fn is_already_closed(error: &AgentApiError) -> bool {
    matches!(error.kind, api::AgentApiErrorKind::Rejected) && error.to_string().contains("closed")
}

/// A child works where its parent does, if its profile may use a machine and names none.
fn inherited_environment(
    profile: &api::ProfileDocument,
    parent: Option<&harness::SessionEnvironment>,
) -> Option<SessionEnvironment> {
    let has_machine = profile
        .environment
        .as_ref()
        .is_some_and(|environment| environment.environment_id.is_some());
    if profile.config.environment_use.is_none() || has_machine {
        return None;
    }
    parent.map(|parent| SessionEnvironment {
        environment_id: Some(parent.environment_id.clone()),
        directory: parent.directory.clone(),
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };

    use api::{AgentApiErrorKind, ProfileDocument};
    use harness::{
        PromiseId, RunId, SessionId, SubagentLimits, ToolBatchId, ToolCallId, TurnId,
        WorkflowToolId, WorkflowToolInvocation, WorkflowToolInvocationId,
        storage::{
            AppendSessionEvents, InMemoryBlobStore, InMemorySessionStore, SessionOrigin,
            SessionOriginKind, SessionStore,
        },
    };
    use temporal_workflow::{SubagentChildRef, SubagentTerminal};
    use tools::subagents::{
        AGENT_RUN_WORKFLOW_SEMANTIC_TYPE, AGENT_RUN_WORKFLOW_TOOL_ID, SubagentResultEnvelope,
        SubagentResultStatus,
    };

    use super::*;

    const UNIVERSE: uuid::Uuid = uuid::Uuid::from_u128(11);

    type StartedRun = (
        String,
        Vec<InputItem>,
        SubmissionId,
        Vec<RunTerminalNotifyIntent>,
    );

    /// Counting fake of the hosted child API.
    #[derive(Default)]
    struct FakeChildRuntime {
        profiles: Mutex<BTreeMap<String, AgentProfile>>,
        start_session_error: Mutex<Option<AgentApiError>>,
        start_run_error: Mutex<Option<AgentApiError>>,
        close_error: Mutex<Option<AgentApiError>>,
        cancelled: Mutex<Vec<(SessionId, SubmissionId)>>,
        liveness_error: Mutex<Option<AgentApiError>>,
        stopped_reason: Mutex<Option<String>>,
        reserved: Mutex<Vec<Option<NewSessionConfig>>>,
        started_sessions: Mutex<Vec<String>>,
        started_runs: Mutex<Vec<StartedRun>>,
        closed: Mutex<Vec<(String, bool)>>,
        media: Mutex<Vec<MediaDescriptor>>,
        sessions: Mutex<Option<Arc<InMemorySessionStore>>>,
    }

    impl FakeChildRuntime {
        fn with_profile(profile_id: &str, revision: u64) -> Arc<Self> {
            let runtime = Self::default();
            runtime.profiles.lock().unwrap().insert(
                profile_id.to_owned(),
                AgentProfile {
                    profile_id: ProfileId::new(profile_id),
                    display_name: Some("Reviewer".to_owned()),
                    description: Some("Reviews things".to_owned()),
                    revision,
                    document: ProfileDocument::default(),
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
            );
            Arc::new(runtime)
        }
    }

    #[async_trait]
    impl SubagentChildRuntime for FakeChildRuntime {
        async fn send_message(
            &self,
            _request: &harness::ToolInvocationCallRequest,
            _to: &str,
            _text: &str,
        ) -> Result<tools::agent_message::AgentMessageOutput, AgentApiError> {
            panic!("assignment service does not deliver passive messages")
        }

        async fn read_profile(&self, profile_id: ProfileId) -> Result<AgentProfile, AgentApiError> {
            self.profiles
                .lock()
                .unwrap()
                .get(profile_id.as_str())
                .cloned()
                .ok_or_else(|| AgentApiError::not_found(format!("profile {profile_id}")))
        }

        async fn new_config(
            &self,
            profile: SessionProfile,
            environment: Option<SessionEnvironment>,
        ) -> Result<NewSessionConfig, AgentApiError> {
            Ok(NewSessionConfig {
                source: profiles::SessionSource::Profile {
                    profile_id: profile.profile_id,
                    revision: profile.revision,
                },
                environment,
                model: api::ModelConfig {
                    provider_id: "openai".to_owned(),
                    api_kind: "openai:responses".to_owned(),
                    model: "test-model".to_owned(),
                },
            })
        }

        async fn reserve_assignment(
            &self,
            execution_id: &str,
            child: CreateSession,
            engine: SessionEngine,
            existing: bool,
            config: Option<NewSessionConfig>,
        ) -> Result<SessionRecord, SessionStoreError> {
            self.reserved.lock().unwrap().push(config);
            let sessions = self.sessions.lock().unwrap().clone().unwrap();
            sessions
                .reserve_subagent_assignment(
                    execution_id,
                    &temporal_workflow::subagent_submission_id(execution_id),
                    child,
                    engine,
                    existing,
                )
                .await
        }

        async fn start_session(&self, session_id: &SessionId) -> Result<(), AgentApiError> {
            if let Some(error) = self.start_session_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.started_sessions
                .lock()
                .unwrap()
                .push(session_id.as_str().to_owned());
            Ok(())
        }

        async fn start_external_session(
            &self,
            session_id: &SessionId,
            target: &harness::SubagentExternalConfig,
            working_directory: Option<&str>,
        ) -> Result<(), AgentApiError> {
            if let Some(error) = self.start_session_error.lock().unwrap().clone() {
                return Err(error);
            }
            let sessions = self.sessions.lock().unwrap().clone().unwrap();
            sessions
                .append(AppendSessionEvents {
                    session_id: session_id.clone(),
                    expected_head: None,
                    events: vec![
                        harness::external::ExternalEvent::Opened {
                            environment_id: target.environment_id.clone(),
                            agent_id: target.agent_id.clone(),
                            cwd: working_directory.map(str::to_owned),
                            driver: "acp".to_owned(),
                        }
                        .uncommitted(100)
                        .unwrap(),
                    ],
                })
                .await
                .unwrap();
            Ok(())
        }
        async fn cancel_submission(
            &self,
            session_id: &SessionId,
            submission: &SubmissionId,
        ) -> Result<(), AgentApiError> {
            self.cancelled
                .lock()
                .unwrap()
                .push((session_id.clone(), submission.clone()));
            Ok(())
        }
        async fn start_run(
            &self,
            session_id: &SessionId,
            input: Vec<InputItem>,
            submission_id: SubmissionId,
            notify_on_terminal: Vec<RunTerminalNotifyIntent>,
        ) -> Result<String, AgentApiError> {
            if let Some(error) = self.start_run_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.started_runs.lock().unwrap().push((
                session_id.as_str().to_owned(),
                input,
                submission_id,
                notify_on_terminal,
            ));
            Ok("run_1".to_owned())
        }

        async fn stopped_reason(
            &self,
            _session_id: &SessionId,
        ) -> Result<Option<String>, AgentApiError> {
            if let Some(error) = self.liveness_error.lock().unwrap().clone() {
                return Err(error);
            }
            Ok(self.stopped_reason.lock().unwrap().clone())
        }

        async fn close_session(
            &self,
            session_id: &SessionId,
            force: bool,
        ) -> Result<(), AgentApiError> {
            self.closed
                .lock()
                .unwrap()
                .push((session_id.as_str().to_owned(), force));
            if let Some(error) = self.close_error.lock().unwrap().clone() {
                return Err(error);
            }
            // Force close removes a row that never opened.
            let sessions = self.sessions.lock().unwrap().clone();
            if let Some(sessions) = sessions {
                sessions
                    .discard_unopened_session(session_id)
                    .await
                    .expect("discard");
            }
            Ok(())
        }

        async fn session_media(
            &self,
            _session_id: &SessionId,
        ) -> Result<Vec<MediaDescriptor>, AgentApiError> {
            Ok(self.media.lock().unwrap().clone())
        }
    }

    struct Harness {
        service: SubagentService,
        sessions: Arc<InMemorySessionStore>,
        blobs: Arc<InMemoryBlobStore>,
        runtime: Arc<FakeChildRuntime>,
    }

    async fn harness(runtime: Arc<FakeChildRuntime>) -> Harness {
        let sessions = Arc::new(InMemorySessionStore::new());
        let blobs = Arc::new(InMemoryBlobStore::new());
        sessions
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: SessionId::new("parent"),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create parent");
        *runtime.sessions.lock().unwrap() = Some(sessions.clone());
        let service = SubagentService::new(
            sessions.clone(),
            blobs.clone(),
            runtime.clone() as Arc<dyn SubagentChildRuntime>,
        );
        Harness {
            service,
            sessions,
            blobs,
            runtime,
        }
    }

    fn reply_promise() -> PromiseId {
        PromiseId::new("promise_7")
    }

    /// A start for `agent_run` of `agent` by `parent`, admitted for
    /// `admitted_agent` with `limits`.
    async fn start_args(
        blobs: &InMemoryBlobStore,
        execution_id: &str,
        parent: &str,
        agent: &str,
        admitted_agent: &str,
        limits: SubagentLimits,
    ) -> WorkflowToolStartArgs {
        let arguments_ref = blobs
            .put_bytes(
                serde_json::to_vec(&AgentCallArgs {
                    agent: Some(agent.to_owned()),
                    environment_agent: None,
                    child_session_id: None,
                    input: "review the change".to_owned(),
                    label: Some("reviewer: change".to_owned()),
                })
                .unwrap(),
            )
            .await
            .expect("put arguments");
        let context_ref = blobs
            .put_bytes(
                serde_json::to_vec(&SubagentExecutionContext::new(
                    parent.to_owned(),
                    3,
                    admitted_agent.to_owned(),
                    limits,
                    Some(harness::SessionEnvironment {
                        environment_id: "environment-parent".to_owned(),
                        directory: Some("shop".to_owned()),
                    }),
                ))
                .unwrap(),
            )
            .await
            .expect("put context");
        let parent_id = SessionId::new(parent);
        WorkflowToolStartArgs {
            universe_id: UNIVERSE,
            holder_workflow_id: temporal_workflow::compose_workflow_id(UNIVERSE, &parent_id),
            execution_id: execution_id.to_owned(),
            invocation: WorkflowToolInvocation {
                invocation_id: WorkflowToolInvocationId::new(format!(
                    "wti:sha256:{}",
                    execution_id
                        .chars()
                        .last()
                        .unwrap_or('a')
                        .to_string()
                        .repeat(64)
                )),
                workflow_tool_id: WorkflowToolId::new(AGENT_RUN_WORKFLOW_TOOL_ID),
                semantic_type: AGENT_RUN_WORKFLOW_SEMANTIC_TYPE.to_owned(),
                schema_revision: 1,
                binding_fingerprint: "binding:v1:test".to_owned(),
                session_universe_id: UNIVERSE,
                session_id: parent_id,
                run_id: RunId::new(3),
                turn_id: TurnId::new(1),
                tool_batch_id: ToolBatchId::new(1),
                tool_call_id: ToolCallId::new("call_agent"),
                arguments_ref,
                execution_context_ref: Some(context_ref),
                completion_promises: Some(BTreeMap::from([(
                    harness::REPLY_COMPLETION_KEY.to_owned(),
                    reply_promise(),
                )])),
            },
        }
    }

    fn opened_event() -> harness::CoreAgentEvent {
        harness::CoreAgentEvent::Lifecycle(harness::CoreAgentLifecycleEvent::Opened {
            origin: Default::default(),
            config: harness::SessionConfig::new(harness::ModelSelection {
                api_kind: harness::ProviderApiKind::OpenAiResponses,
                provider_id: "openai".to_owned(),
                model: "test-model".to_owned(),
            }),
        })
    }

    async fn append_lifecycle(
        sessions: &InMemorySessionStore,
        session_id: &str,
        events: Vec<harness::CoreAgentEvent>,
    ) {
        sessions
            .append(AppendSessionEvents {
                session_id: SessionId::new(session_id),
                expected_head: None,
                events: events
                    .iter()
                    .map(|event| harness::session::UncommittedStoredEvent {
                        observed_at_ms: 101,
                        joins: Default::default(),
                        event: harness::CoreAgentCodec.encode_event(event).unwrap(),
                    })
                    .collect(),
            })
            .await
            .unwrap();
    }

    fn prepared(result: SubagentPrepareActivityResult) -> (SubagentChildRef, Option<u64>) {
        match result {
            SubagentPrepareActivityResult::Prepared {
                child,
                run_timeout_ms,
                ..
            } => (child, run_timeout_ms),
            SubagentPrepareActivityResult::Rejected { .. } => panic!("expected a prepared child"),
        }
    }

    async fn rejection_message(
        blobs: &InMemoryBlobStore,
        result: SubagentPrepareActivityResult,
    ) -> String {
        match result {
            SubagentPrepareActivityResult::Rejected { error_ref } => {
                let value: serde_json::Value =
                    serde_json::from_slice(&blobs.read_bytes(&error_ref).await.expect("read"))
                        .expect("decode rejection");
                value["error"].as_str().expect("error text").to_owned()
            }
            SubagentPrepareActivityResult::Prepared { .. } => panic!("expected a rejection"),
        }
    }

    fn finished(
        status: RunStatus,
        output: Option<harness::ContentRef>,
        failure_message_ref: Option<BlobRef>,
    ) -> SubagentLivenessActivityResult {
        SubagentLivenessActivityResult::Finished {
            terminal: SubagentTerminal::Run {
                status,
                output,
                failure_message_ref,
            },
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn liveness_recovers_the_assigned_native_run_even_when_temporal_is_unavailable() {
        use harness::{
            CoreAgentCodec, CoreAgentEvent, RunEvent, RunFailure, RunFailureKind,
            storage::UncommittedStoredEvent,
        };

        let h = harness(FakeChildRuntime::with_profile("reviewer", 1)).await;
        let start = reusable_start(&h, "wte:a", None, None).await;
        let (child, _) = prepared(h.service.prepare(start, 100).await.unwrap());
        let id = child.session_id.as_str();
        append_lifecycle(&h.sessions, id, vec![opened_event()]).await;
        let output = harness::ContentRef {
            content_ref: BlobRef::from_bytes(b"provider response"),
            media_type: Some("application/json".into()),
            provider_kind: Some("openai".into()),
        };
        let failure = BlobRef::from_bytes(b"request rejected");
        let events = [
            RunEvent::Completed {
                run_id: RunId::new(1),
                output: Some(output.clone()),
            },
            RunEvent::Failed {
                run_id: RunId::new(2),
                failure: RunFailure {
                    kind: RunFailureKind::RequestRejected,
                    message_ref: Some(failure.clone()),
                    entry_ids: vec![],
                },
            },
            RunEvent::Cancelled {
                run_id: RunId::new(3),
            },
            RunEvent::ForceCancelled {
                run_id: RunId::new(4),
            },
            RunEvent::QueuedCancelled {
                run_id: RunId::new(5),
                requested_by: None,
            },
            RunEvent::Started {
                run_id: RunId::new(6),
            },
        ];
        let session_id = SessionId::new(id);
        h.sessions
            .append(AppendSessionEvents {
                expected_head: h.sessions.head(&session_id).await.unwrap(),
                session_id,
                events: (1..)
                    .zip(events)
                    .map(|(id, event)| UncommittedStoredEvent {
                        observed_at_ms: 102,
                        joins: [("run_id".to_owned(), id.to_string())].into(),
                        event: CoreAgentCodec
                            .encode_event(&CoreAgentEvent::Run(event))
                            .unwrap(),
                    })
                    .collect(),
            })
            .await
            .unwrap();

        *h.runtime.liveness_error.lock().unwrap() = Some(AgentApiError::internal("unavailable"));
        assert_eq!(
            h.service.liveness(id, Some(1)).await.unwrap(),
            finished(RunStatus::Completed, Some(output), None)
        );
        assert_eq!(
            h.service.liveness(id, Some(2)).await.unwrap(),
            finished(RunStatus::Failed, None, Some(failure))
        );
        for run_id in 3..=5 {
            assert_eq!(
                h.service.liveness(id, Some(run_id)).await.unwrap(),
                finished(RunStatus::Cancelled, None, None)
            );
        }
        *h.runtime.liveness_error.lock().unwrap() = None;
        for run_id in [None, Some(6), Some(7)] {
            assert_eq!(
                h.service.liveness(id, run_id).await.unwrap(),
                SubagentLivenessActivityResult::Running
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn liveness_recovers_external_text_and_terminals_even_after_the_workflow_stops() {
        use harness::external::{ExternalEvent, ExternalRunFailure};

        let h = harness(Arc::new(FakeChildRuntime::default())).await;
        let start = reusable_start(&h, "wte:a", None, Some(("local", "codex"))).await;
        let (child, _) = prepared(h.service.prepare(start, 100).await.unwrap());
        let id = child.session_id.as_str();
        let session_id = SessionId::new(id);
        let output = BlobRef::from_bytes(b"final answer");
        let events = [
            ExternalEvent::RunCompleted {
                run_id: 1,
                output_ref: Some(output.clone()),
                stop_reason: "done".into(),
            },
            ExternalEvent::RunFailed {
                run_id: 2,
                reason: "inline only".into(),
                failure: ExternalRunFailure::Agent,
            },
            ExternalEvent::RunInterrupted {
                run_id: 3,
                reason: "disconnected".into(),
            },
            ExternalEvent::RunCancelled { run_id: 4 },
            ExternalEvent::RunStarted { run_id: 5 },
        ];
        h.sessions
            .append(AppendSessionEvents {
                expected_head: h.sessions.head(&session_id).await.unwrap(),
                session_id,
                events: events
                    .iter()
                    .map(|event| event.uncommitted(101).unwrap())
                    .collect(),
            })
            .await
            .unwrap();
        *h.runtime.stopped_reason.lock().unwrap() = Some("stopped".into());
        assert_eq!(
            h.service.liveness(id, Some(1)).await.unwrap(),
            finished(
                RunStatus::Completed,
                Some(harness::ContentRef::text(output)),
                None
            )
        );
        for run_id in [2, 3] {
            assert_eq!(
                h.service.liveness(id, Some(run_id)).await.unwrap(),
                finished(RunStatus::Failed, None, None)
            );
        }
        assert_eq!(
            h.service.liveness(id, Some(4)).await.unwrap(),
            finished(RunStatus::Cancelled, None, None)
        );
        assert_eq!(
            h.service.liveness(id, Some(5)).await.unwrap(),
            SubagentLivenessActivityResult::Stopped {
                reason: "stopped".into()
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn liveness_reports_a_stopped_child_and_passes_errors_up() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        let h = harness(runtime.clone()).await;
        assert_eq!(
            h.service
                .liveness("agent_child", None)
                .await
                .expect("liveness"),
            SubagentLivenessActivityResult::Running
        );
        *runtime.stopped_reason.lock().unwrap() = Some("it stopped".to_owned());
        assert_eq!(
            h.service
                .liveness("agent_child", None)
                .await
                .expect("liveness"),
            SubagentLivenessActivityResult::Stopped {
                reason: "it stopped".to_owned()
            }
        );
        // An error is no statement about the child: the workflow asks again later.
        *runtime.liveness_error.lock().unwrap() = Some(AgentApiError::internal("blip"));
        assert_eq!(
            h.service
                .liveness("agent_child", None)
                .await
                .expect_err("the blip is passed up")
                .kind,
            api::AgentApiErrorKind::Internal
        );
    }

    #[test]
    fn a_child_works_where_its_parent_does_unless_its_profile_names_a_machine() {
        let parent = harness::SessionEnvironment {
            environment_id: "parent".to_owned(),
            directory: Some("shop".to_owned()),
        };
        let place = |id: Option<&str>, directory: Option<&str>| SessionEnvironment {
            environment_id: id.map(str::to_owned),
            directory: directory.map(str::to_owned),
        };
        let mut profile = ProfileDocument::default();
        assert_eq!(inherited_environment(&profile, Some(&parent)), None);
        profile.config.environment_use = Some(api::EnvironmentUse {
            access: api::EnvironmentAccess::Read,
            instructions: false,
            skills: false,
            mcp_servers: false,
            agents: false,
        });
        assert_eq!(inherited_environment(&profile, None), None);
        let inherited = Some(place(Some("parent"), Some("shop")));
        assert_eq!(inherited_environment(&profile, Some(&parent)), inherited);
        // A directory alone is no machine.
        profile.environment = Some(place(None, Some("docs")));
        assert_eq!(inherited_environment(&profile, Some(&parent)), inherited);
        profile.environment = Some(place(Some("own"), None));
        assert_eq!(inherited_environment(&profile, Some(&parent)), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_creates_the_child_with_its_origin_and_starts_its_run() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 4);
        let h = harness(runtime).await;
        let limits = SubagentLimits {
            run_timeout_ms: Some(30_000),
            ..SubagentLimits::default()
        };
        let start = start_args(&h.blobs, "wte:a", "parent", "reviewer", "reviewer", limits).await;

        let (child, run_timeout_ms) = prepared(
            h.service
                .prepare(start.clone(), 100)
                .await
                .expect("prepare"),
        );
        assert_eq!(child.session_id, child_session_id("wte:a").as_str());
        assert_eq!(child.run_id, 1);
        assert_eq!(child.agent_profile_id, "reviewer");
        assert_eq!(run_timeout_ms, Some(30_000));

        let record = h
            .sessions
            .load_session(&SessionId::new(&child.session_id))
            .await
            .expect("load")
            .expect("child row reserved");
        assert_eq!(record.display_name.as_deref(), Some("reviewer: change"));
        assert_eq!(record.display_name_source, Some(DisplayNameSource::Agent));
        let origin = record.origin.expect("origin");
        assert_eq!(origin.kind, SessionOriginKind::Subagent);
        assert_eq!(origin.parent_session_id.as_str(), "parent");
        assert_eq!(origin.root_session_id.as_str(), "parent");
        assert_eq!(origin.parent_run_id, 3);
        assert_eq!(origin.depth, 1);
        assert_eq!(
            origin.agent,
            SubagentOriginAgent::Profile {
                profile_id: "reviewer".into(),
                profile_revision: 4
            }
        );
        assert_eq!(origin.limits, limits);
        assert_eq!(
            origin.invocation_id,
            start.invocation.invocation_id.as_str()
        );

        let started = h.runtime.started_sessions.lock().unwrap().clone();
        assert_eq!(started.len(), 1);
        assert_eq!(started[0], child.session_id);
        let config = h.runtime.reserved.lock().unwrap()[0]
            .clone()
            .expect("config");
        assert_eq!(
            config.source,
            profiles::SessionSource::Profile {
                profile_id: ProfileId::new("reviewer"),
                revision: Some(4),
            }
        );
        assert_eq!(config.environment, None, "this profile uses no machine");
        let runs = h.runtime.started_runs.lock().unwrap().clone();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].0, child.session_id);
        assert_eq!(
            runs[0].1,
            vec![InputItem::Text {
                provenance_ref: None,
                origin: None,
                text: "review the change".to_owned()
            }]
        );
        assert_eq!(
            runs[0].3,
            vec![RunTerminalNotifyIntent {
                holder_workflow_id: temporal_workflow::compose_workflow_tool_execution_id(
                    start.universe_id,
                    "wte:a"
                ),
                token: reply_promise().as_str().to_owned(),
            }],
            "the child's terminal must be addressed to the execution with the reply promise as token"
        );
        assert!(h.runtime.closed.lock().unwrap().is_empty());
    }

    /// Construct the pinned execution context that tool admission supplies for
    /// a later assignment, with a fresh run and reply correlation.
    async fn reusable_start(
        h: &Harness,
        execution: &str,
        child: Option<&str>,
        external_agent: Option<(&str, &str)>,
    ) -> WorkflowToolStartArgs {
        let mut start = start_args(
            &h.blobs,
            execution,
            "parent",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;
        let context_ref = start.invocation.execution_context_ref.as_ref().unwrap();
        let mut context: SubagentExecutionContext = h.service.read_json(context_ref).await.unwrap();
        context.external =
            external_agent.map(
                |(environment_id, agent_id)| harness::SubagentExternalConfig {
                    environment_id: environment_id.to_owned(),
                    agent_id: agent_id.to_owned(),
                },
            );
        if let Some(external) = &context.external {
            context.agent_profile_id.clone_from(&external.agent_id);
        }
        let mut args: AgentCallArgs = h
            .service
            .read_json(&start.invocation.arguments_ref)
            .await
            .unwrap();
        if let Some(id) = child {
            start.invocation.run_id = RunId::new(4);
            context.parent_run_id = 4;
            context.child_session_id = Some(id.to_owned());
            args.agent = None;
            args.child_session_id = Some(id.to_owned());
            args.input = "recheck the fix".into();
            args.label = None;
        } else if let Some(external) = &context.external {
            args.agent = None;
            args.environment_agent = Some(external.agent_id.clone());
        }
        start.invocation.arguments_ref = h
            .blobs
            .put_bytes(serde_json::to_vec(&args).unwrap())
            .await
            .unwrap();
        start.invocation.execution_context_ref = Some(
            h.blobs
                .put_bytes(serde_json::to_vec(&context).unwrap())
                .await
                .unwrap(),
        );
        start
    }

    async fn set_label(h: &Harness, start: &mut WorkflowToolStartArgs, label: Option<&str>) {
        let mut args: AgentCallArgs = h
            .service
            .read_json(&start.invocation.arguments_ref)
            .await
            .unwrap();
        args.label = label.map(str::to_owned);
        start.invocation.arguments_ref = h
            .blobs
            .put_bytes(serde_json::to_vec(&args).unwrap())
            .await
            .unwrap();
    }

    async fn assert_name(h: &Harness, id: &SessionId, name: &str, source: DisplayNameSource) {
        let record = h.sessions.load_session(id).await.unwrap().unwrap();
        assert_eq!(record.display_name.as_deref(), Some(name));
        assert_eq!(record.display_name_source, Some(source));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn busy_child_relabels_once_per_assignment_and_preserves_a_newer_user_name() {
        for external in [None, Some(("local", "codex"))] {
            let h = harness(FakeChildRuntime::with_profile("reviewer", 1)).await;
            let mut start = reusable_start(&h, "wte:a", None, external).await;
            set_label(&h, &mut start, None).await;
            let (child, _) = prepared(h.service.prepare(start.clone(), 100).await.unwrap());
            let id = SessionId::new(&child.session_id);
            let default = if external.is_some() {
                "codex"
            } else {
                "Reviewer"
            };
            assert_name(&h, &id, default, DisplayNameSource::System).await;

            let mut relabel = reusable_start(&h, "wte:b", Some(&child.session_id), external).await;
            set_label(&h, &mut relabel, Some("Rollback review")).await;
            if external.is_none() {
                // The native fake leaves the opening event to the test.
                assert!(matches!(
                    h.service.prepare(relabel.clone(), 101).await,
                    Err(error) if error.kind == AgentApiErrorKind::OperationPending
                ));
                assert!(
                    h.sessions
                        .subagent_assignment_child("wte:b")
                        .await
                        .unwrap()
                        .is_none()
                );
                assert_name(&h, &id, default, DisplayNameSource::System).await;
                append_lifecycle(&h.sessions, &child.session_id, vec![opened_event()]).await;
            }
            prepared(h.service.prepare(relabel.clone(), 102).await.unwrap());
            assert_name(&h, &id, "Rollback review", DisplayNameSource::Agent).await;
            h.sessions
                .set_session_display_name(
                    &id,
                    Some("User choice".into()),
                    Some(DisplayNameSource::User),
                )
                .await
                .unwrap();
            let reuse = reusable_start(&h, "wte:c", Some(&child.session_id), external).await;
            for request in [relabel.clone(), start, reuse] {
                prepared(h.service.prepare(request, 103).await.unwrap());
                assert_name(&h, &id, "User choice", DisplayNameSource::User).await;
            }
            // A late retry after release is rejected before it can restore its label.
            h.sessions
                .release_subagent_assignment("wte:b", &SessionId::new("parent"))
                .await
                .unwrap();
            assert!(matches!(
                h.service.prepare(relabel, 104).await.unwrap(),
                SubagentPrepareActivityResult::Rejected { .. }
            ));
            assert_name(&h, &id, "User choice", DisplayNameSource::User).await;

            let mut next = reusable_start(&h, "wte:d", Some(&child.session_id), external).await;
            set_label(&h, &mut next, Some("Final review")).await;
            prepared(h.service.prepare(next, 105).await.unwrap());
            assert_name(&h, &id, "Final review", DisplayNameSource::Agent).await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_later_assignment_reuses_the_child_and_cancels_only_its_submission() {
        let h = harness(FakeChildRuntime::with_profile("reviewer", 1)).await;
        let start = reusable_start(&h, "wte:a", None, None).await;
        let (first, _) = prepared(h.service.prepare(start, 100).await.unwrap());
        append_lifecycle(&h.sessions, &first.session_id, vec![opened_event()]).await;
        h.service
            .resolve(
                first.clone(),
                SubagentTerminal::Run {
                    status: RunStatus::Completed,
                    output: None,
                    failure_message_ref: None,
                },
            )
            .await
            .unwrap();
        let parent = SessionId::new("parent");
        h.service
            .finish_assignment("wte:a", &parent, false)
            .await
            .unwrap();

        let next = reusable_start(&h, "wte:b", Some(&first.session_id), None).await;
        let (second, _) = prepared(h.service.prepare(next, 200).await.unwrap());
        assert_eq!(first.session_id, second.session_id);
        assert_eq!(h.runtime.started_sessions.lock().unwrap().len(), 1);
        let runs = h.runtime.started_runs.lock().unwrap().clone();
        assert_eq!(runs.len(), 2);
        assert_ne!(runs[0].2, runs[1].2);
        assert_ne!(runs[0].3, runs[1].3);
        h.service
            .finish_assignment("wte:b", &parent, true)
            .await
            .unwrap();
        assert_eq!(
            *h.runtime.cancelled.lock().unwrap(),
            [(SessionId::new(second.session_id), runs[1].2.clone())]
        );
        assert!(h.runtime.closed.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_retry_after_native_open_uses_the_pinned_session_and_submission() {
        let h = harness(FakeChildRuntime::with_profile("reviewer", 1)).await;
        let start = reusable_start(&h, "wte:a", None, None).await;
        let (first, _) = prepared(h.service.prepare(start.clone(), 100).await.unwrap());
        append_lifecycle(&h.sessions, &first.session_id, vec![opened_event()]).await;
        h.runtime.profiles.lock().unwrap().clear();
        let (retried, _) = prepared(h.service.prepare(start, 101).await.unwrap());
        assert_eq!(first, retried);
        assert_eq!(h.runtime.started_sessions.lock().unwrap().len(), 1);
        let runs = h.runtime.started_runs.lock().unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0], runs[1]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_external_followup_requires_the_original_agent_binding() {
        let h = harness(Arc::new(FakeChildRuntime::default())).await;
        let start = reusable_start(&h, "wte:a", None, Some(("local", "codex"))).await;
        let (child, _) = prepared(h.service.prepare(start, 100).await.unwrap());
        let first = reusable_start(
            &h,
            "wte:b",
            Some(&child.session_id),
            Some(("local", "codex")),
        )
        .await;
        let (resumed, _) = prepared(h.service.prepare(first, 200).await.unwrap());
        assert_eq!(resumed.session_id, child.session_id);
        for binding in [("local", "claude"), ("other", "codex")] {
            let mut remapped =
                reusable_start(&h, "wte:c", Some(&child.session_id), Some(binding)).await;
            set_label(&h, &mut remapped, Some("Wrong binding")).await;
            assert!(matches!(
                h.service.prepare(remapped, 300).await.unwrap(),
                SubagentPrepareActivityResult::Rejected { .. }
            ));
        }
        assert_name(
            &h,
            &SessionId::new(&child.session_id),
            "reviewer: change",
            DisplayNameSource::Agent,
        )
        .await;
        assert_eq!(h.runtime.started_runs.lock().unwrap().len(), 2);
        assert!(h.runtime.closed.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_external_open_discards_its_reservation_and_fences_late_prepare() {
        let h = harness(Arc::new(FakeChildRuntime::default())).await;
        *h.runtime.start_session_error.lock().unwrap() =
            Some(AgentApiError::internal("transport unavailable"));
        let start = reusable_start(&h, "wte:a", None, Some(("local", "codex"))).await;
        assert!(h.service.prepare(start.clone(), 100).await.is_err());
        h.service
            .finish_assignment("wte:a", &SessionId::new("parent"), true)
            .await
            .unwrap();
        assert!(
            h.sessions
                .load_session(&child_session_id("wte:a"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            h.service.prepare(start, 120).await.unwrap(),
            SubagentPrepareActivityResult::Rejected { .. }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_retry_reuses_the_reserved_child() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        let h = harness(runtime).await;
        let start = start_args(
            &h.blobs,
            "wte:a",
            "parent",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;

        let first = h
            .service
            .prepare(start.clone(), 100)
            .await
            .expect("first prepare");
        let second = h
            .service
            .prepare(start, 200)
            .await
            .expect("retried prepare");
        assert_eq!(first, second);
        let listed = h
            .sessions
            .list_sessions(harness::storage::ListSessions {
                limit: 10,
                trees: vec![SessionId::new("parent")],
                subagent: Some(true),
                ..Default::default()
            })
            .await
            .expect("list")
            .sessions;
        assert_eq!(listed.len(), 1, "a retry must not reserve a second slot");
        assert_eq!(
            h.runtime.started_runs.lock().unwrap().len(),
            2,
            "the run start is re-issued with the same submission id"
        );
        let runs = h.runtime.started_runs.lock().unwrap().clone();
        assert_eq!(runs[0].2, runs[1].2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_rejects_an_agent_other_than_the_admitted_one() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        let h = harness(runtime).await;
        let start = start_args(
            &h.blobs,
            "wte:a",
            "parent",
            "planner",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;

        let result = h.service.prepare(start, 100).await.expect("prepare");
        let message = rejection_message(&h.blobs, result).await;
        assert!(
            message.contains("does not match the admitted agent"),
            "{message}"
        );
        assert!(h.runtime.started_sessions.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_rejects_a_missing_profile_without_reserving() {
        let runtime = Arc::new(FakeChildRuntime::default());
        let h = harness(runtime).await;
        let start = start_args(
            &h.blobs,
            "wte:a",
            "parent",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;

        let result = h.service.prepare(start, 100).await.expect("prepare");
        let message = rejection_message(&h.blobs, result).await;
        assert!(
            message.contains("agent profile does not exist"),
            "{message}"
        );
        assert!(
            h.sessions
                .load_session(&child_session_id("wte:a"))
                .await
                .expect("load")
                .is_none(),
            "no child row without a profile"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_rejects_when_the_root_limit_is_exceeded() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        let h = harness(runtime).await;
        let limits = SubagentLimits {
            max_concurrent: 1,
            ..SubagentLimits::default()
        };
        let first = start_args(&h.blobs, "wte:a", "parent", "reviewer", "reviewer", limits).await;
        let second = start_args(&h.blobs, "wte:b", "parent", "reviewer", "reviewer", limits).await;

        assert!(matches!(
            h.service.prepare(first, 100).await.expect("first prepare"),
            SubagentPrepareActivityResult::Prepared { .. }
        ));
        let result = h
            .service
            .prepare(second, 101)
            .await
            .expect("second prepare");
        let message = rejection_message(&h.blobs, result).await;
        assert!(message.contains("maxConcurrent 1"), "{message}");
        assert!(message.contains("Await one"), "{message}");
        assert_eq!(h.runtime.started_sessions.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_attenuates_the_grant_by_the_parents_origin() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        let h = harness(runtime).await;
        // `mid` is itself a depth-1 child of `root` with tighter limits; it
        // counts as one open descendant of `root` itself.
        let parent_limits = SubagentLimits {
            max_depth: 3,
            max_concurrent: 2,
            run_timeout_ms: Some(5_000),
        };
        h.sessions
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: SessionId::new("root"),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create root");
        h.sessions
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: SessionId::new("mid"),
                display_name: None,
                display_name_source: None,
                origin: Some(SessionOrigin {
                    kind: SessionOriginKind::Subagent,
                    parent_session_id: SessionId::new("root"),
                    parent_run_id: 1,
                    root_session_id: SessionId::new("root"),
                    depth: 1,
                    invocation_id: format!("wti:sha256:{}", "c".repeat(64)),
                    agent: harness::storage::SubagentOriginAgent::Profile {
                        profile_id: "planner".to_owned(),
                        profile_revision: 1,
                    },
                    limits: parent_limits,
                }),
                delete_after_close_ms: None,
                created_at_ms: 2,
            })
            .await
            .expect("create mid");
        let start = start_args(
            &h.blobs,
            "wte:a",
            "mid",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;

        let (child, run_timeout_ms) =
            prepared(h.service.prepare(start, 100).await.expect("prepare"));
        assert_eq!(
            run_timeout_ms,
            Some(5_000),
            "deadline attenuated by the parent's origin"
        );
        let origin = h
            .sessions
            .load_session(&SessionId::new(&child.session_id))
            .await
            .expect("load")
            .expect("child")
            .origin
            .expect("origin");
        assert_eq!(origin.root_session_id.as_str(), "root");
        assert_eq!(origin.parent_session_id.as_str(), "mid");
        assert_eq!(origin.depth, 2);
        assert_eq!(
            origin.limits,
            SubagentLimits {
                max_depth: 2,
                max_concurrent: 2,
                run_timeout_ms: Some(5_000),
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_turns_a_caller_error_on_child_start_into_a_rejection_and_closes_the_child() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        *runtime.start_session_error.lock().unwrap() =
            Some(AgentApiError::rejected("MCP server wiki does not exist"));
        let h = harness(runtime).await;
        let start = start_args(
            &h.blobs,
            "wte:a",
            "parent",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;

        let result = h.service.prepare(start, 100).await.expect("prepare");
        let message = rejection_message(&h.blobs, result).await;
        assert!(message.contains("could not be started"), "{message}");
        assert!(
            message.contains("MCP server wiki does not exist"),
            "{message}"
        );
        assert_eq!(
            h.sessions
                .load_session(&child_session_id("wte:a"))
                .await
                .unwrap(),
            None,
            "the reservation of a child that never opened is gone"
        );
        assert_eq!(
            h.runtime.closed.lock().unwrap().clone(),
            vec![(child_session_id("wte:a").as_str().to_owned(), true)],
            "force close has to stop an execution that may be waiting to open it"
        );
        assert!(h.runtime.started_runs.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_rejects_a_profile_with_no_model_when_the_universe_has_no_default() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        *runtime.start_session_error.lock().unwrap() = Some(AgentApiError::model_default_unset(
            api::ModelDefaultSlot::AgentRun,
        ));
        let h = harness(runtime).await;
        let start = start_args(
            &h.blobs,
            "wte:a",
            "parent",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;

        let result = h.service.prepare(start, 100).await.expect("prepare");
        let message = rejection_message(&h.blobs, result).await;
        assert!(message.contains("could not be started"), "{message}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_turns_a_refused_brief_into_a_rejection_and_keeps_the_child() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        *runtime.start_run_error.lock().unwrap() = Some(AgentApiError::invalid_request(
            "a text input of about 64000 tokens cannot fit this model's window of 32000 tokens",
        ));
        let h = harness(runtime).await;
        let start = start_args(
            &h.blobs,
            "wte:a",
            "parent",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;

        let result = h.service.prepare(start, 100).await.expect("prepare");
        let message = rejection_message(&h.blobs, result).await;
        assert!(message.contains("window of 32000 tokens"), "{message}");
        assert!(h.runtime.closed.lock().unwrap().is_empty());
        assert!(
            h.sessions
                .load_session(&child_session_id("wte:a"))
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_surfaces_an_infrastructure_error_on_run_start() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        *runtime.start_run_error.lock().unwrap() =
            Some(AgentApiError::internal("temporal unavailable"));
        let h = harness(runtime).await;
        let start = start_args(
            &h.blobs,
            "wte:a",
            "parent",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;

        let error = h
            .service
            .prepare(start, 100)
            .await
            .expect_err("infrastructure error");
        assert_eq!(error.kind, AgentApiErrorKind::Internal);
        assert!(
            h.sessions
                .load_session(&child_session_id("wte:a"))
                .await
                .unwrap()
                .is_some(),
            "a retryable error keeps the child for the retry"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_rejected_delegation_leaves_the_root_tree_deletable() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        *runtime.start_session_error.lock().unwrap() =
            Some(AgentApiError::rejected("MCP server wiki does not exist"));
        let h = harness(runtime).await;
        let start = start_args(
            &h.blobs,
            "wte:a",
            "parent",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;
        h.service.prepare(start, 100).await.expect("prepare");

        let parent = SessionId::new("parent");
        append_lifecycle(
            &h.sessions,
            "parent",
            vec![
                opened_event(),
                harness::CoreAgentEvent::Lifecycle(harness::CoreAgentLifecycleEvent::Closed),
            ],
        )
        .await;
        let deleted = h
            .sessions
            .delete_closed_sessions(harness::storage::DeleteClosedSessions {
                session_id: parent,
                cascade: true,
                due_at_or_before_ms: None,
            })
            .await
            .expect("nothing open blocks the tree");
        assert_eq!(deleted.deleted_session_ids.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_surfaces_an_infrastructure_error_on_child_start() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        *runtime.start_session_error.lock().unwrap() =
            Some(AgentApiError::internal("temporal unavailable"));
        let h = harness(runtime).await;
        let start = start_args(
            &h.blobs,
            "wte:a",
            "parent",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;

        let error = h
            .service
            .prepare(start, 100)
            .await
            .expect_err("infrastructure error");
        assert_eq!(error.kind, AgentApiErrorKind::Internal);
        assert!(
            h.runtime.closed.lock().unwrap().is_empty(),
            "a retryable error keeps the child for the retry"
        );
    }

    async fn envelope_of(
        blobs: &InMemoryBlobStore,
        resolution: &PromiseResolution,
    ) -> SubagentResultEnvelope {
        let payload_ref = match resolution {
            PromiseResolution::Resolved { payload_ref, .. } => payload_ref.clone(),
            PromiseResolution::Failed { error_ref, .. } => error_ref.clone(),
            other => panic!("unexpected resolution {other:?}"),
        }
        .expect("payload ref");
        serde_json::from_slice(&blobs.read_bytes(&payload_ref).await.expect("read"))
            .expect("decode envelope")
    }

    fn child_ref() -> SubagentChildRef {
        SubagentChildRef {
            session_id: "agent_child".to_owned(),
            run_id: 5,
            agent_profile_id: "reviewer".to_owned(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resolve_maps_a_completed_run_to_a_resolved_envelope() {
        let runtime = Arc::new(FakeChildRuntime::default());
        let h = harness(runtime).await;
        let output = h
            .blobs
            .put_bytes(b"looks good".to_vec())
            .await
            .expect("put output");

        let resolution = h
            .service
            .resolve(
                child_ref(),
                SubagentTerminal::Run {
                    status: RunStatus::Completed,
                    output: Some(harness::ContentRef::text(output)),
                    failure_message_ref: None,
                },
            )
            .await
            .expect("resolve");
        assert!(matches!(resolution, PromiseResolution::Resolved { .. }));
        let envelope = envelope_of(&h.blobs, &resolution).await;
        assert_eq!(envelope.status, SubagentResultStatus::Completed);
        assert_eq!(envelope.agent, "reviewer");
        assert_eq!(envelope.session_id, "agent_child");
        assert_eq!(envelope.run_id.as_deref(), Some("run_5"));
        assert_eq!(envelope.output.as_deref(), Some("looks good"));
        assert_eq!(envelope.error, None);
        assert!(h.runtime.closed.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resolve_hands_up_the_media_the_child_linked_by_handle_in_link_order() {
        let runtime = Arc::new(FakeChildRuntime::default());
        let png = MediaDescriptor::new(
            BlobRef::from_bytes(b"png bytes"),
            "image/png",
            Some("render.png"),
        )
        .expect("png");
        let pdf = MediaDescriptor::new(BlobRef::from_bytes(b"%PDF"), "application/pdf", None)
            .expect("pdf");
        let unseen = MediaDescriptor::new(BlobRef::from_bytes(b"other"), "image/jpeg", None)
            .expect("unseen");
        *runtime.media.lock().unwrap() = vec![png.clone(), pdf.clone()];
        let h = harness(runtime).await;
        let text = format!(
            "The brief is [here]({}), the render ![r]({}) and again {}; not ours: {}",
            pdf.handle, png.handle, png.handle, unseen.handle
        );
        let output = h.blobs.put_bytes(text.into_bytes()).await.expect("output");

        let resolution = h
            .service
            .resolve(
                child_ref(),
                SubagentTerminal::Run {
                    status: RunStatus::Completed,
                    output: Some(harness::ContentRef::text(output.clone())),
                    failure_message_ref: None,
                },
            )
            .await
            .expect("resolve");
        let envelope = envelope_of(&h.blobs, &resolution).await;
        assert_eq!(
            envelope.attachments,
            vec![
                Attachment::Media(pdf.clone()),
                Attachment::Media(png.clone())
            ]
        );

        // A failed run hands nothing up even when its text links media.
        let failed = h
            .service
            .resolve(
                child_ref(),
                SubagentTerminal::Run {
                    status: RunStatus::Failed,
                    output: Some(harness::ContentRef::text(output)),
                    failure_message_ref: None,
                },
            )
            .await
            .expect("resolve failed");
        let envelope = envelope_of(&h.blobs, &failed).await;
        assert!(envelope.attachments.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn file_handoff_uses_recorded_versions_and_retains_them_for_nested_results() {
        use harness::storage::{AppendSessionEvents, BlobEdge, UncommittedStoredEvent};
        let mut h = harness(Arc::new(FakeChildRuntime::default())).await;
        h.service = h.service.with_blob_graph(Some(h.blobs.clone()));
        let original = h
            .blobs
            .put_bytes(b"original report".to_vec())
            .await
            .unwrap();
        let reference = harness::FileAttachment::new(original.clone(), "report.txt".into(), None);
        let unwanted = harness::FileAttachment::new(
            h.blobs.put_bytes(b"intermediate".to_vec()).await.unwrap(),
            "intermediate.txt".into(),
            None,
        );
        let child_id = SessionId::new("agent_child");
        h.sessions
            .create_session(CreateSession {
                session_id: child_id.clone(),
                metadata: Default::default(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let completion = |attachments| {
            harness::CoreAgentEvent::Tool(harness::ToolEvent::CallCompleted {
                run_id: harness::RunId::new(5),
                turn_id: harness::TurnId::new(1),
                batch_id: harness::ToolBatchId::new(1),
                result: harness::ToolCallResult {
                    attachments,
                    call_id: harness::ToolCallId::new("call"),
                    status: harness::ToolCallStatus::Succeeded,
                    output_ref: None,
                    model_visible_context_entries: vec![],
                    error_ref: None,
                    effects: Vec::new(),
                    duration_ms: None,
                    output_bytes: None,
                    truncated: false,
                },
            })
        };
        h.sessions
            .append(AppendSessionEvents {
                session_id: child_id.clone(),
                expected_head: None,
                events: vec![UncommittedStoredEvent {
                    observed_at_ms: 1,
                    joins: Default::default(),
                    event: harness::CoreAgentCodec
                        .encode_event(&completion(vec![
                            Attachment::File(reference.clone()),
                            Attachment::File(unwanted.clone()),
                        ]))
                        .unwrap(),
                }],
            })
            .await
            .unwrap();
        let text = format!(
            "[report]({}) unknown file:000000000000000000000000",
            reference.handle
        );
        let output = h.blobs.put_bytes(text.into_bytes()).await.unwrap();
        let resolution = h
            .service
            .resolve(
                child_ref(),
                SubagentTerminal::Run {
                    status: RunStatus::Completed,
                    output: Some(harness::ContentRef::text(output.clone())),
                    failure_message_ref: None,
                },
            )
            .await
            .unwrap();
        let envelope = envelope_of(&h.blobs, &resolution).await;
        assert_eq!(
            envelope.attachments,
            vec![Attachment::File(reference.clone())]
        );
        let PromiseResolution::Resolved {
            payload_ref: Some(payload),
            ..
        } = resolution
        else {
            panic!("resolved payload");
        };
        assert!(
            h.blobs
                .edges()
                .contains(&BlobEdge::contains(payload, original.clone()))
        );
        // A parent completion carries the same facts, so another level can forward
        // them without the original workspace, environment, or child context.
        h.sessions
            .append(AppendSessionEvents {
                session_id: SessionId::new("parent"),
                expected_head: None,
                events: vec![UncommittedStoredEvent {
                    observed_at_ms: 2,
                    joins: Default::default(),
                    event: harness::CoreAgentCodec
                        .encode_event(&completion(vec![Attachment::File(reference.clone())]))
                        .unwrap(),
                }],
            })
            .await
            .unwrap();
        assert_eq!(
            h.service
                .linked_attachments("parent", &reference.handle)
                .await
                .unwrap(),
            envelope.attachments
        );
        assert_eq!(
            h.blobs.read_bytes(&original).await.unwrap(),
            b"original report"
        );
        for status in [RunStatus::Failed, RunStatus::Cancelled] {
            let resolution = h
                .service
                .resolve(
                    child_ref(),
                    SubagentTerminal::Run {
                        status,
                        output: Some(harness::ContentRef::text(output.clone())),
                        failure_message_ref: None,
                    },
                )
                .await
                .unwrap();
            assert!(
                envelope_of(&h.blobs, &resolution)
                    .await
                    .attachments
                    .is_empty()
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_child_output_projects_text_without_exposing_provider_metadata() {
        let h = harness(Arc::new(FakeChildRuntime::default())).await;
        let bytes = serde_json::to_vec(&serde_json::json!([
            {"type":"text", "text":"Answer: "},
            {"type":"text", "text":"42", "citations":[{"encrypted_index":"provider-only"}]}
        ]))
        .unwrap();
        let content_ref = h.blobs.put_bytes(bytes).await.unwrap();
        let resolution = h
            .service
            .resolve(
                child_ref(),
                SubagentTerminal::Run {
                    status: RunStatus::Completed,
                    output: Some(harness::ContentRef {
                        content_ref,
                        media_type: Some("application/json".into()),
                        provider_kind: Some(
                            llm_clients::content::ANTHROPIC_MESSAGES_TEXT_BLOCKS_PROVIDER_KIND
                                .into(),
                        ),
                    }),
                    failure_message_ref: None,
                },
            )
            .await
            .unwrap();
        let envelope = envelope_of(&h.blobs, &resolution).await;
        assert_eq!(envelope.output.as_deref(), Some("Answer: 42"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resolve_maps_failed_cancelled_stopped_and_deadline_terminals_to_failed_envelopes() {
        let runtime = Arc::new(FakeChildRuntime::default());
        let h = harness(runtime).await;
        let failure_ref = h
            .blobs
            .put_bytes(b"provider exploded".to_vec())
            .await
            .expect("put failure");

        let failed = h
            .service
            .resolve(
                child_ref(),
                SubagentTerminal::Run {
                    status: RunStatus::Failed,
                    output: None,
                    failure_message_ref: Some(failure_ref),
                },
            )
            .await
            .expect("resolve failed");
        assert!(matches!(failed, PromiseResolution::Failed { .. }));
        let envelope = envelope_of(&h.blobs, &failed).await;
        assert_eq!(envelope.status, SubagentResultStatus::Failed);
        assert_eq!(envelope.error.as_deref(), Some("provider exploded"));

        let cancelled = h
            .service
            .resolve(
                child_ref(),
                SubagentTerminal::Run {
                    status: RunStatus::Cancelled,
                    output: None,
                    failure_message_ref: None,
                },
            )
            .await
            .expect("resolve cancelled");
        assert!(matches!(cancelled, PromiseResolution::Failed { .. }));
        assert_eq!(
            envelope_of(&h.blobs, &cancelled).await.status,
            SubagentResultStatus::Cancelled
        );

        let stopped = h
            .service
            .resolve(
                child_ref(),
                SubagentTerminal::SessionStopped {
                    reason: "its workflow execution was terminated".to_owned(),
                },
            )
            .await
            .expect("resolve a stopped session");
        assert!(matches!(stopped, PromiseResolution::Failed { .. }));
        let envelope = envelope_of(&h.blobs, &stopped).await;
        assert_eq!(envelope.status, SubagentResultStatus::Failed);
        assert_eq!(
            envelope.error.as_deref(),
            Some(
                "the sub-agent's session stopped before its run finished: its workflow execution was terminated"
            )
        );
        assert_eq!(envelope.output, None);

        let deadline = h
            .service
            .resolve(child_ref(), SubagentTerminal::Deadline)
            .await
            .expect("resolve deadline");
        assert!(matches!(deadline, PromiseResolution::Failed { .. }));
        let envelope = envelope_of(&h.blobs, &deadline).await;
        assert_eq!(envelope.status, SubagentResultStatus::Deadline);
        assert!(
            envelope
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("deadline")
        );
        assert_eq!(envelope.output, None);
        assert!(h.runtime.closed.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn close_tolerates_a_missing_or_already_closed_child() {
        let runtime = Arc::new(FakeChildRuntime::default());
        let h = harness(runtime).await;

        *h.runtime.close_error.lock().unwrap() = Some(AgentApiError::not_found("session"));
        h.service
            .close("agent_child")
            .await
            .expect("missing child is fine");
        *h.runtime.close_error.lock().unwrap() =
            Some(AgentApiError::rejected("session is already closed"));
        h.service
            .close("agent_child")
            .await
            .expect("closed child is fine");
        *h.runtime.close_error.lock().unwrap() = Some(AgentApiError::forbidden());
        h.service
            .close("agent_child")
            .await
            .expect("a refusal for a row that is gone is fine");
        *h.runtime.close_error.lock().unwrap() = Some(AgentApiError::internal("store down"));
        let error = h
            .service
            .close("agent_child")
            .await
            .expect_err("infrastructure error");
        assert_eq!(error.kind, AgentApiErrorKind::Internal);
    }

    #[test]
    fn a_missing_profile_reads_as_not_found_and_a_store_failure_does_not() {
        assert_eq!(
            profile_read_error(profiles::ProfileError::NotFound {
                profile_id: ProfileId::new("reviewer"),
            })
            .kind,
            AgentApiErrorKind::NotFound
        );
        assert_eq!(
            profile_read_error(profiles::ProfileError::Unreadable {
                profile_id: ProfileId::new("reviewer"),
                revision: 2,
                message: "unknown field".to_owned(),
            })
            .kind,
            AgentApiErrorKind::NotFound
        );
        assert_eq!(
            profile_read_error(profiles::ProfileError::Store {
                message: "store down".to_owned(),
            })
            .kind,
            AgentApiErrorKind::Internal
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prepare_rejects_a_child_id_held_by_an_unrelated_session() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        let h = harness(runtime).await;
        h.sessions
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: child_session_id("wte:a"),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let start = start_args(
            &h.blobs,
            "wte:a",
            "parent",
            "reviewer",
            "reviewer",
            SubagentLimits::default(),
        )
        .await;
        let result = h.service.prepare(start, 100).await.expect("prepare");
        let message = rejection_message(&h.blobs, result).await;
        assert!(message.contains("child binding differs"), "{message}");
        assert!(
            h.sessions
                .load_session(&child_session_id("wte:a"))
                .await
                .unwrap()
                .is_some(),
            "a rejection leaves a session it does not own alone"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn close_keeps_a_refusal_for_a_child_that_still_exists() {
        let runtime = Arc::new(FakeChildRuntime::default());
        let h = harness(runtime).await;
        *h.runtime.close_error.lock().unwrap() = Some(AgentApiError::forbidden());
        append_lifecycle(&h.sessions, "parent", vec![opened_event()]).await;
        let error = h
            .service
            .close("parent")
            .await
            .expect_err("the row is there and the close was refused");
        assert_eq!(error.kind, AgentApiErrorKind::Forbidden);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_parent_closes_only_its_own_idle_children() {
        let h = harness(FakeChildRuntime::with_profile("reviewer", 1)).await;
        let start = reusable_start(&h, "wte:a", None, None).await;
        let (child, _) = prepared(h.service.prepare(start, 100).await.unwrap());
        append_lifecycle(&h.sessions, &child.session_id, vec![opened_event()]).await;
        let parent = SessionId::new("parent");
        let child_id = SessionId::new(child.session_id.clone());
        let close = |caller: &SessionId, target: &SessionId| {
            let (caller, target) = (caller.clone(), target.clone());
            let (sessions, runtime) = (h.sessions.clone(), h.runtime.clone());
            async move {
                close_owned_child(sessions.as_ref(), runtime.as_ref(), &caller, &target)
                    .await
                    .expect("close outcome")
            }
        };

        assert_eq!(
            close(&parent, &child_id).await,
            OwnedChildClose::AssignmentOutstanding
        );
        assert_eq!(
            close(&child_id, &parent).await,
            OwnedChildClose::NotOwnedChild,
            "a child cannot close its parent"
        );
        assert_eq!(
            close(&parent, &SessionId::new("agent_missing")).await,
            OwnedChildClose::NotOwnedChild
        );
        assert!(h.runtime.closed.lock().unwrap().is_empty());

        h.service
            .finish_assignment("wte:a", &parent, false)
            .await
            .unwrap();
        assert_eq!(close(&parent, &child_id).await, OwnedChildClose::Closed);
        assert_eq!(
            *h.runtime.closed.lock().unwrap(),
            [(child.session_id.clone(), true)],
            "the parent's close path force-closes the child and its descendants"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn closing_an_already_closed_child_succeeds_despite_a_leftover_slot() {
        let h = harness(FakeChildRuntime::with_profile("reviewer", 1)).await;
        let start = reusable_start(&h, "wte:a", None, None).await;
        let (child, _) = prepared(h.service.prepare(start, 100).await.unwrap());
        // The execution was terminated with its workflow and never released.
        append_lifecycle(
            &h.sessions,
            &child.session_id,
            vec![
                opened_event(),
                harness::CoreAgentEvent::Lifecycle(harness::CoreAgentLifecycleEvent::Closed),
            ],
        )
        .await;
        *h.runtime.close_error.lock().unwrap() =
            Some(AgentApiError::rejected("session is already closed"));
        assert_eq!(
            close_owned_child(
                h.sessions.as_ref(),
                h.runtime.as_ref(),
                &SessionId::new("parent"),
                &SessionId::new(child.session_id.clone()),
            )
            .await
            .expect("close outcome"),
            OwnedChildClose::Closed
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_session_ids_are_stable_and_distinct_per_execution() {
        assert_eq!(child_session_id("wte:a"), child_session_id("wte:a"));
        assert_ne!(child_session_id("wte:a"), child_session_id("wte:b"));
        assert!(child_session_id("wte:a").as_str().starts_with("agent_"));
        assert_eq!(
            child_session_id("wte:a").as_str().len(),
            "agent_".len() + 32
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finishing_an_assignment_frees_a_slot_while_its_child_stays_open() {
        let runtime = FakeChildRuntime::with_profile("reviewer", 1);
        let h = harness(runtime).await;
        let limits = SubagentLimits {
            max_concurrent: 1,
            ..SubagentLimits::default()
        };
        let first = start_args(&h.blobs, "wte:a", "parent", "reviewer", "reviewer", limits).await;
        let second = start_args(&h.blobs, "wte:b", "parent", "reviewer", "reviewer", limits).await;
        let (child, _) = prepared(h.service.prepare(first, 100).await.expect("first prepare"));
        let message = rejection_message(
            &h.blobs,
            h.service
                .prepare(second.clone(), 101)
                .await
                .expect("second prepare"),
        )
        .await;
        assert!(message.contains("maxConcurrent"), "{message}");

        h.service
            .finish_assignment("wte:a", &SessionId::new("parent"), false)
            .await
            .expect("release assignment");
        assert!(
            h.sessions
                .load_session(&SessionId::new(child.session_id))
                .await
                .unwrap()
                .is_some()
        );
        assert!(matches!(
            h.service.prepare(second, 102).await.expect("third prepare"),
            SubagentPrepareActivityResult::Prepared { .. }
        ));
    }
}
