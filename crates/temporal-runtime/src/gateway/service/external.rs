//! Gateway operations shared by sessions whose agent is supervised by envd.
use super::*;
use api_projection::external::{ExternalRun, external_runs};
use harness::external::{ExternalCodec, ExternalConfigValue, ExternalEvent};
use harness::storage::{ReadRunRecordEntries, SessionEngine as StoredEngine, SessionRecord};
use session_lifecycle::StoppedExecution;

/// Reason recorded for a process a force close gave up on without its controller.
const FORCE_CLOSE_REASON: &str = "the session was force closed without its controller";
/// How long a force close tries to stop the agent process. Past it, the
/// environment's read lease stops it.
const FORCE_CLOSE_STOP_BUDGET: Duration = Duration::from_secs(15);
const FORCE_CLOSE_USER_AGENT: &str = "lightspeed-external-session-close";

fn log_error(error: crate::external_log::ExternalLogError) -> AgentApiError {
    match error {
        crate::external_log::ExternalLogError::Store(error) => map_session_store_error(error),
        error => AgentApiError::internal(error.to_string()),
    }
}

pub(super) fn config_engine_mismatch() -> AgentApiError {
    AgentApiError::new(
        AgentApiErrorKind::SessionCapabilityUnavailable,
        "configuration document does not match the session engine",
    )
}

pub(super) fn parse_config(
    config: ExternalSessionConfig,
) -> Result<BTreeMap<String, ExternalConfigValue>, AgentApiError> {
    // This document is retained in Temporal input and in the read projection.
    // A selection cannot use more space than the advertised menu.
    if serde_json::to_vec(&config.options)
        .map_err(|e| AgentApiError::internal(e.to_string()))?
        .len()
        > acp::MAX_CONFIG_BYTES
    {
        return Err(AgentApiError::invalid_request(
            "external settings exceed 128 KiB",
        ));
    }
    config
        .options
        .into_iter()
        .map(|(id, value)| {
            if id.trim().is_empty() {
                return Err(AgentApiError::invalid_request("empty external option ID"));
            }
            input::reject_nul("option ID", &id)?;
            let value = match value {
                ExternalOptionValue::String(value) => {
                    input::reject_nul("option value", &value)?;
                    ExternalConfigValue::String(value)
                }
                ExternalOptionValue::Boolean(value) => ExternalConfigValue::Boolean(value),
            };
            Ok((id, value))
        })
        .collect()
}

fn external_config_view(options: BTreeMap<String, ExternalConfigValue>) -> ExternalSessionConfig {
    ExternalSessionConfig {
        kind: ExternalSessionConfigKind::External,
        options: options
            .into_iter()
            .map(|(id, value)| {
                let value = match value {
                    ExternalConfigValue::String(value) => ExternalOptionValue::String(value),
                    ExternalConfigValue::Boolean(value) => ExternalOptionValue::Boolean(value),
                };
                (id, value)
            })
            .collect(),
    }
}

fn require_open(record: &SessionRecord) -> Result<(), AgentApiError> {
    if record.lifecycle_status == harness::storage::SessionLifecycleStatus::Open {
        Ok(())
    } else {
        Err(AgentApiError::rejected(format!(
            "session is not open: {}",
            record.session_id
        )))
    }
}

pub(super) fn engine_view(engine: StoredEngine) -> api::SessionEngine {
    match engine {
        StoredEngine::External => api::SessionEngine::External,
        StoredEngine::Core => api::SessionEngine::Core,
    }
}

pub(super) fn mutation_view(record: &SessionRecord) -> SessionMutationView {
    SessionMutationView {
        id: record.session_id.to_string(),
        lifecycle_status: match record.lifecycle_status {
            harness::storage::SessionLifecycleStatus::New => SessionLifecycleStatus::New,
            harness::storage::SessionLifecycleStatus::Open => SessionLifecycleStatus::Open,
            harness::storage::SessionLifecycleStatus::Closed => SessionLifecycleStatus::Closed,
        },
        head_cursor: record.head.as_ref().map(|h| event_cursor(h.seq)),
        activity: api_projection::record_activity(record),
        config_revision: record
            .summary
            .external_config
            .as_ref()
            .map_or(0, |config| config.revision),
        context_revision: 0,
    }
}

impl GatewayAgentApi {
    pub(super) async fn put_external_config(
        &self,
        record: &SessionRecord,
        config: ExternalSessionConfig,
        expected_revision: Option<u64>,
    ) -> Result<SessionConfigPutResponse, AgentApiError> {
        require_open(record)?;
        self.prepare_session_operation(
            &record.session_id,
            temporal_workflow::SessionOperation::ConfigureExternal {
                options: parse_config(config)?,
                expected_revision,
            },
        )
        .await?;
        let session = self.session_mutation_view_by_id(&record.session_id).await?;
        Ok(SessionConfigPutResponse { session })
    }

    pub(super) async fn discover_external_options(
        &self,
        record: &SessionRecord,
    ) -> Result<SessionConfigOptionsResponse, AgentApiError> {
        require_open(record)?;
        self.prepare_session_operation(
            &record.session_id,
            temporal_workflow::SessionOperation::DiscoverExternalOptions,
        )
        .await?;
        let snapshot = self
            .client
            .get_workflow_handle::<temporal_workflow::ExternalSessionWorkflow>(
                self.workflow_id_for(&record.session_id),
            )
            .query(
                temporal_workflow::ExternalSessionWorkflow::config_options,
                (),
                WorkflowQueryOptions::default(),
            )
            .await
            .map_err(map_workflow_query_error)?;
        // The driver and public API use the same wire shape for supported controls.
        let options = serde_json::to_value(snapshot.options)
            .and_then(serde_json::from_value)
            .map_err(|e| AgentApiError::internal(e.to_string()))?;
        Ok(SessionConfigOptionsResponse {
            config_revision: snapshot.revision,
            config: external_config_view(snapshot.overrides),
            requires_confirmation: snapshot.requires_confirmation,
            options,
        })
    }

    pub(super) async fn external_record(
        &self,
        id: &SessionId,
    ) -> Result<Option<SessionRecord>, AgentApiError> {
        Ok(self
            .store
            .load_session(id)
            .await
            .map_err(map_session_store_error)?
            .filter(|r| r.engine == StoredEngine::External))
    }

    pub(super) async fn create_external_session(
        &self,
        args: temporal_workflow::ExternalSessionArgs,
        visibility: Option<Visibility>,
        stopped: StoppedExecution,
    ) -> Result<SessionStartResponse, AgentApiError> {
        let id = args.session_id.clone();
        let environment_id = args.environment_id.to_string();
        if !self
            .permitted(
                MethodAccess::Universe(UniverseAction::UseResource),
                Some(&ResourceRef::Environment(environment_id.clone())),
            )
            .await?
        {
            return Err(AgentApiError::forbidden());
        }
        environment_protocol::ids::AgentId::new(&args.agent_id)
            .map_err(|e| AgentApiError::invalid_request(e.to_string()))?;
        if let Some(cwd) = &args.working_directory {
            environment_protocol::paths::EnvironmentPath::new(cwd)
                .map_err(|e| AgentApiError::invalid_request(e.to_string()))?;
        }
        let selection = SessionEngineInput::External {
            environment_id,
            agent_id: args.agent_id.clone(),
            cwd: args.working_directory.clone(),
        };
        let start = self
            .client
            .start_workflow(
                temporal_workflow::ExternalSessionWorkflow::run,
                args,
                WorkflowStartOptions::new(self.task_queue.clone(), self.workflow_id_for(&id))
                    .id_reuse_policy(
                        temporalio_client::WorkflowIdReusePolicy::AllowDuplicateFailedOnly,
                    )
                    .build(),
            )
            .await
            .map_err(map_workflow_start_error);
        if let Err(error) = start
            && error.kind != AgentApiErrorKind::Conflict
        {
            return Err(error);
        }
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            id.as_str(),
        );
        let deadline = Instant::now() + self.operation_timeout;
        loop {
            if let Some(record) = self
                .store
                .load_session(&id)
                .await
                .map_err(map_session_store_error)?
            {
                if record.engine != StoredEngine::External {
                    return Err(AgentApiError::conflict(
                        "session already uses the core engine",
                    ));
                }
                if record.head.is_some() {
                    return self
                        .retry_external_session(&record, Some(&selection), visibility, stopped)
                        .await;
                }
            }
            if let Some(error) = self
                .query_status_optional(&id)
                .await?
                .and_then(|s| s.setup_error)
            {
                return Err(error);
            }
            if Instant::now() >= deadline {
                return Err(AgentApiError::operation_pending(format!(
                    "external session opening: {id}"
                )));
            }
            store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
        }
    }

    /// The binding the session's log opened with.
    async fn opened_binding(
        &self,
        id: &SessionId,
    ) -> Result<(String, String, Option<String>), AgentApiError> {
        let page = self
            .store
            .read_after(ReadSessionEvents {
                session_id: id.clone(),
                after: None,
                limit: 1,
            })
            .await
            .map_err(map_session_store_error)?;
        let event = page
            .entries
            .first()
            .ok_or_else(|| AgentApiError::operation_pending("external session is opening"))?;
        match ExternalCodec
            .decode_event(&event.event)
            .map_err(|e| AgentApiError::internal(e.to_string()))?
        {
            ExternalEvent::Opened {
                environment_id,
                agent_id,
                cwd,
                ..
            } => Ok((environment_id, agent_id, cwd)),
            _ => Err(AgentApiError::internal(
                "external session has no opening event",
            )),
        }
    }

    pub(super) async fn retry_external_session(
        &self,
        record: &SessionRecord,
        selection: Option<&SessionEngineInput>,
        visibility: Option<Visibility>,
        stopped: StoppedExecution,
    ) -> Result<SessionStartResponse, AgentApiError> {
        if let Some(requested) = selection {
            let (environment_id, agent_id, cwd) = self.opened_binding(&record.session_id).await?;
            let same_binding = matches!(
                requested,
                SessionEngineInput::External {
                    environment_id: requested_env,
                    agent_id: requested_agent,
                    cwd: requested_cwd,
                } if requested_env == &environment_id
                    && requested_agent == &agent_id
                    && (requested_cwd.is_none() || requested_cwd == &cwd)
            );
            if !same_binding {
                return Err(AgentApiError::conflict(
                    "session already uses a different engine, agent or working directory",
                ));
            }
        }
        if record.lifecycle_status == harness::storage::SessionLifecycleStatus::New {
            return Err(AgentApiError::operation_pending(
                "external session is opening",
            ));
        }
        let mut current = None;
        if record.lifecycle_status == harness::storage::SessionLifecycleStatus::Open
            && self.execution_liveness(&record.session_id).await?
                != workflow::ExecutionLiveness::Running
        {
            match stopped {
                StoppedExecution::Restart => {
                    current = Some(self.restart_stopped_external(record).await?);
                }
                StoppedExecution::Report => {
                    return Err(workflow::session_execution_stopped_error(
                        &record.session_id,
                    ));
                }
            }
        }
        self.record_session_creator(&record.session_id, visibility)
            .await?;
        Ok(SessionStartResponse {
            session: mutation_view(current.as_ref().unwrap_or(record)),
        })
    }

    /// `session/restart` of an external session. A new controller folds the
    /// log, ends an in-flight run as interrupted and stops the recorded
    /// process; the next run loads the recorded conversation in a fresh one.
    pub(super) async fn restart_external_session(
        &self,
        record: &SessionRecord,
    ) -> Result<SessionRestartResponse, AgentApiError> {
        let id = &record.session_id;
        match record.lifecycle_status {
            harness::storage::SessionLifecycleStatus::Closed => {
                return Err(AgentApiError::rejected(format!(
                    "session is not open: {id}"
                )));
            }
            harness::storage::SessionLifecycleStatus::New => {
                return Err(AgentApiError::rejected(format!(
                    "external session {id} never opened, so it cannot be restarted. Close it \
                     with force and start a new one"
                )));
            }
            harness::storage::SessionLifecycleStatus::Open => {}
        }
        if self.execution_liveness(id).await? == workflow::ExecutionLiveness::Running {
            return Ok(SessionRestartResponse {
                session: mutation_view(record),
                restarted: false,
            });
        }
        let current = self.restart_stopped_external(record).await?;
        Ok(SessionRestartResponse {
            session: mutation_view(&current),
            restarted: true,
        })
    }

    /// Start a controller for an open session whose last one stopped, and
    /// wait until it is ready. Losing a race to another restart is success.
    async fn restart_stopped_external(
        &self,
        record: &SessionRecord,
    ) -> Result<SessionRecord, AgentApiError> {
        let id = &record.session_id;
        let (environment_id, agent_id, cwd) = self.opened_binding(id).await?;
        let environment = harness::EnvironmentId::try_new(environment_id)
            .map_err(|e| AgentApiError::internal(e.to_string()))?;
        // The row exists, so name, metadata and retention are the stored ones,
        // and the log holds the settings in effect.
        let mut args = temporal_workflow::ExternalSessionArgs::new(
            self.universe_id(),
            id.clone(),
            environment,
            agent_id,
            cwd,
        );
        args.parent_session_id = record
            .origin
            .as_ref()
            .map(|origin| origin.parent_session_id.clone());
        let started = self
            .client
            .start_workflow(
                temporal_workflow::ExternalSessionWorkflow::run,
                args,
                WorkflowStartOptions::new(self.task_queue.clone(), self.workflow_id_for(id))
                    .id_reuse_policy(temporalio_client::WorkflowIdReusePolicy::AllowDuplicate)
                    .build(),
            )
            .await
            .map_err(map_workflow_start_error);
        if let Err(error) = started
            && error.kind != AgentApiErrorKind::Conflict
        {
            return Err(error);
        }
        self.store
            .record_execution_failure(id, None, None, now_ms()?.max(0) as u64)
            .await
            .map_err(map_session_store_error)?;
        let deadline = Instant::now() + self.operation_timeout;
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            id.as_str(),
        );
        loop {
            if let Some(status) = self.query_status_optional(id).await? {
                if let Some(error) = status.setup_error {
                    return Err(error);
                }
                if let Some(error) = status.fatal_error {
                    return Err(AgentApiError::internal(error));
                }
                if status.ready {
                    return self.load_session_record(id).await;
                }
            }
            if Instant::now() >= deadline {
                return Err(AgentApiError::operation_pending(format!(
                    "external session is restarting: {id}"
                )));
            }
            store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
        }
    }

    async fn external_run_entries(
        &self,
        id: &SessionId,
        before: u64,
        limit: usize,
    ) -> Result<Vec<harness::storage::StoredSessionEntry>, AgentApiError> {
        self.store
            .read_run_record_entries(ReadRunRecordEntries {
                session_id: id.clone(),
                before: RunId::new(before),
                limit,
            })
            .await
            .map_err(map_session_store_error)
    }

    pub(super) async fn external_run(
        &self,
        record: &SessionRecord,
        run: RunId,
    ) -> Result<ExternalRun, AgentApiError> {
        let missing = || AgentApiError::not_found(format!("run not found: {}", api_run_id(run)));
        if run.as_u64() > record.summary.latest_external_run_id.unwrap_or(0) {
            return Err(missing());
        }
        let entries = self
            .external_run_entries(&record.session_id, run.as_u64() + 1, 1)
            .await?;
        external_runs(&entries)?
            .remove(&run.as_u64())
            .ok_or_else(missing)
    }

    pub(super) async fn external_run_list(
        &self,
        record: &SessionRecord,
        cursor: Option<RunId>,
        limit: usize,
    ) -> Result<RunListResponse, AgentApiError> {
        let upper = record.summary.latest_external_run_id.unwrap_or(0) + 1;
        let before = cursor.map_or(upper, |c| upper.min(c.as_u64()));
        let records = external_runs(
            &self
                .external_run_entries(&record.session_id, before, limit + 1)
                .await?,
        )?;
        let has_older_runs = records.len() > limit;
        let mut runs = Vec::new();
        for run in records.values().rev().take(limit) {
            runs.push(run.summary(self.store.as_ref()).await?);
        }
        let next_cursor = runs.last().filter(|_| has_older_runs).map(|r| r.id.clone());
        Ok(RunListResponse {
            runs,
            next_cursor,
            has_older_runs,
        })
    }

    pub(super) async fn external_session_page(
        &self,
        record: SessionRecord,
        limit: usize,
    ) -> Result<(SessionView, Option<String>, bool), AgentApiError> {
        let mutation = mutation_view(&record);
        let root = self.load_retention_root(&record).await?;
        let retention = session_retention_view(&record, &root);
        let access = self
            .access_summary(&ResourceRef::Session(mutation.id.clone()))
            .await?;
        let page = self.external_run_list(&record, None, limit).await?;
        let active_run = if let Some(active) = record.summary.active_external_run_id {
            match page
                .runs
                .iter()
                .find(|r| r.id == api_run_id(RunId::new(active)))
            {
                Some(run) => Some(run.clone()),
                None => Some(
                    self.external_run(&record, RunId::new(active))
                        .await?
                        .summary(self.store.as_ref())
                        .await?,
                ),
            }
        } else {
            None
        };
        let view = SessionView {
            engine: api::SessionEngine::External,
            external_agent_id: record.summary.external_agent_id,
            external_cwd: record.summary.external_cwd,
            supports_steering: record.summary.external_supports_steering,
            id: mutation.id,
            display_name: record.display_name,
            metadata: record.metadata,
            lifecycle_status: mutation.lifecycle_status,
            execution_failure: None,
            activity: mutation.activity,
            closed_at_ms: record.closed_at_ms,
            retention,
            access,
            lifecycle_controlled: record.lifecycle_controlled,
            config_revision: mutation.config_revision,
            config: Some(
                external_config_view(record.summary.external_config.unwrap_or_default().options)
                    .into(),
            ),
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.updated_at_ms,
            runs: page.runs,
            active_run,
            active_context: Default::default(),
            active_tools: Default::default(),
            active_environment_id: record.summary.active_environment_id,
            integration: None,
            origin: record
                .origin
                .as_ref()
                .map(api_projection::session_origin_to_api)
                .transpose()?,
        };
        Ok((view, page.next_cursor, page.has_older_runs))
    }

    /// A parent can change its environment grants between tool admission and
    /// workflow dispatch, or between assignments to the same child.
    pub(super) async fn require_current_delegation_grant(
        &self,
        origin: &harness::storage::SessionOrigin,
    ) -> Result<(), AgentApiError> {
        let parent = self.load_session_state(&origin.parent_session_id).await?;
        let features = parent.state.lifecycle.config.as_ref().map(|c| &c.features);
        if parent.state.lifecycle.status == CoreAgentStatus::Open
            && features.is_some_and(|f| {
                f.subagents
                    .as_ref()
                    .is_some_and(|grant| origin.agent.permitted_by(grant, f.environments.as_ref()))
            })
        {
            Ok(())
        } else {
            Err(AgentApiError::rejected(
                "child's delegate binding is no longer granted",
            ))
        }
    }

    pub(super) async fn start_external_run(
        &self,
        record: &SessionRecord,
        source: RunStartSource,
        submission: Option<String>,
        config: Option<RunStartConfig>,
        notify: Option<RunTerminalNotificationInput>,
        assignment_notifications: Option<Vec<harness::RunTerminalNotifyIntent>>,
    ) -> Result<RunStartResponse, AgentApiError> {
        if config.is_some() {
            return Err(AgentApiError::new(
                AgentApiErrorKind::SessionCapabilityUnavailable,
                "run configuration overrides require the core engine",
            ));
        }
        let RunStartSource::Input { items } = source;
        let input = self.external_text_input(&items).await?;
        let source = harness::RunRequestSource::Input { input };
        let delegated_assignment = assignment_notifications.is_some();
        let notify = run_terminal_notify_intents(
            None,
            notify,
            assignment_notifications.unwrap_or_default(),
        )?;
        let submission = match submission {
            Some(value) => SubmissionId::try_new(value)
                .map_err(|e| AgentApiError::invalid_request(e.to_string()))?,
            None => self.allocate_submission_id(),
        };
        // A retry can outlive the workflow's bounded status response.
        if let Some(entry) = self
            .store
            .external_run_submission(&record.session_id, &submission)
            .await
            .map_err(map_session_store_error)?
        {
            let ExternalEvent::RunAccepted {
                run_id,
                source: original,
                notify_on_terminal,
                ..
            } = ExternalCodec
                .decode_event(&entry.event)
                .map_err(|e| AgentApiError::internal(e.to_string()))?
            else {
                return Err(AgentApiError::internal(
                    "external submission index returned a different event",
                ));
            };
            if !original.matches_request(&source) || notify_on_terminal != notify {
                return Err(duplicate_submission_error(&submission));
            }
            return Ok(RunStartResponse {
                run: self
                    .project_run_summary_by_id(&record.session_id, RunId::new(run_id))
                    .await?,
            });
        }
        if record.lifecycle_status != harness::storage::SessionLifecycleStatus::Open {
            return Err(AgentApiError::rejected("external session is closed"));
        }
        if delegated_assignment {
            let origin = record
                .origin
                .as_ref()
                .ok_or_else(|| AgentApiError::conflict("missing external child reservation"))?;
            self.require_current_delegation_grant(origin).await?;
        }
        let command = CoreAgentCommand::RequestRun(harness::RunRequestCommand {
            submission_id: Some(submission.clone()),
            source,
            run_config: RunConfig::default(),
            input_limit_tokens: None,
            notify_on_terminal: notify,
            requested_by: self.requested_by()?,
        });
        let token = self
            .submit_core_command(&record.session_id, command)
            .await?;
        let run = self
            .wait_for_run_accepted(&record.session_id, &submission, &token)
            .await?;
        Ok(RunStartResponse { run })
    }

    async fn external_text_input(
        &self,
        items: &[InputItem],
    ) -> Result<Vec<ContextEntryInput>, AgentApiError> {
        if items
            .iter()
            .any(|i| !matches!(i, InputItem::Text { .. } | InputItem::TextRef { .. }))
        {
            return Err(AgentApiError::new(
                AgentApiErrorKind::SessionCapabilityUnavailable,
                "this external driver accepts text input",
            ));
        }
        run_input_from_api(self.store.as_ref(), items).await
    }

    pub(super) async fn steer_external_run(
        &self,
        record: &SessionRecord,
        run_id: RunId,
        items: &[InputItem],
        submission_id: SubmissionId,
    ) -> Result<RunSteerResponse, AgentApiError> {
        let session_id = &record.session_id;
        let run = self.external_run(record, run_id).await?;
        let input = self.external_text_input(items).await?;
        if let Some(receipt) = self
            .external_steering_receipt(session_id, run_id, &submission_id, &input)
            .await?
        {
            return Ok(receipt);
        }
        require_open(record)?;
        if !matches!(run.status, api::RunStatus::Running | api::RunStatus::Parked)
            || record.summary.active_external_run_id != Some(run_id.as_u64())
        {
            return Err(AgentApiError::rejected(format!(
                "external run is not active for steering: {}",
                api_run_id(run_id)
            )));
        }
        if !record.summary.external_supports_steering {
            return Err(AgentApiError::new(
                AgentApiErrorKind::SessionCapabilityUnavailable,
                "this external agent does not advertise live steering",
            ));
        }
        let token = self
            .submit_core_command(
                session_id,
                CoreAgentCommand::RequestRunSteering {
                    run_id,
                    submission_id: submission_id.clone(),
                    input: input.clone(),
                    requested_by: self.requested_by()?,
                },
            )
            .await?;
        let deadline = Instant::now() + self.operation_timeout;
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        );
        loop {
            let current = self.load_session_record(session_id).await?;
            let status = self.query_status_optional(session_id).await;
            // A concurrent retry can reach the workflow after this submission
            // landed and its run finished. The durable receipt takes precedence.
            if let Some(receipt) = self
                .external_steering_receipt(session_id, run_id, &submission_id, &input)
                .await?
            {
                return Ok(receipt);
            }
            if let Some(status) = status? {
                workflow::check_command_status(&status, &token)?;
            }
            if current.summary.active_external_run_id != Some(run_id.as_u64()) {
                // A lost agent may have received the request before it disconnected.
                return Err(AgentApiError::rejected(format!(
                    "external run ended without a confirmed steering result: {}",
                    api_run_id(run_id)
                )));
            }
            if Instant::now() >= deadline {
                return Err(workflow::steering_pending_error(run_id, &submission_id));
            }
            store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
        }
    }

    async fn external_steering_receipt(
        &self,
        session_id: &SessionId,
        run_id: RunId,
        submission_id: &SubmissionId,
        input: &[ContextEntryInput],
    ) -> Result<Option<RunSteerResponse>, AgentApiError> {
        let Some(entry) = self
            .store
            .external_submission_event(session_id, submission_id, Some(run_id))
            .await
            .map_err(map_session_store_error)?
        else {
            return Ok(None);
        };
        let ExternalEvent::SteeringAccepted {
            input: original, ..
        } = ExternalCodec
            .decode_event(&entry.event)
            .map_err(|e| AgentApiError::internal(e.to_string()))?
        else {
            return Err(AgentApiError::internal(
                "unexpected external steering receipt",
            ));
        };
        if original != input {
            return Err(AgentApiError::conflict(
                "submission ID already belongs to different steering input",
            ));
        }
        Ok(Some(RunSteerResponse {
            steering_id: api_steering_id(harness::SteeringId::new(entry.position.seq.as_u64())),
            run: self.project_run_summary_by_id(session_id, run_id).await?,
        }))
    }

    pub(super) async fn cancel_external_run(
        &self,
        record: &SessionRecord,
        run_id: RunId,
    ) -> Result<RunCancelResponse, AgentApiError> {
        let run = self.external_run(record, run_id).await?;
        if matches!(
            run.status,
            api::RunStatus::Completed | api::RunStatus::Failed | api::RunStatus::Cancelled
        ) {
            return Err(AgentApiError::rejected("run is already terminal"));
        }
        let token = self
            .submit_core_command(
                &record.session_id,
                CoreAgentCommand::CancelRun {
                    run_id,
                    requested_by: self.requested_by()?,
                },
            )
            .await?;
        let deadline = Instant::now() + self.operation_timeout;
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            record.session_id.as_str(),
        );
        loop {
            if let Some(status) = self.query_status_optional(&record.session_id).await? {
                workflow::check_command_status(&status, &token)?;
            }
            let run = self.external_run(record, run_id).await?;
            if matches!(
                run.status,
                api::RunStatus::Cancelling
                    | api::RunStatus::Cancelled
                    | api::RunStatus::Completed
                    | api::RunStatus::Failed
            ) {
                return Ok(RunCancelResponse {
                    run: run.summary(self.store.as_ref()).await?,
                });
            }
            if Instant::now() >= deadline {
                return Err(AgentApiError::operation_pending(
                    "external run cancellation is pending",
                ));
            }
            store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
        }
    }

    pub(super) async fn close_external_session(
        &self,
        record: &SessionRecord,
        force: bool,
    ) -> Result<SessionCloseResponse, AgentApiError> {
        if record.lifecycle_status == harness::storage::SessionLifecycleStatus::Closed {
            return Ok(SessionCloseResponse {
                session: mutation_view(record),
            });
        }
        let id = &record.session_id;
        if force
            && record.head.is_none()
            && record.origin.is_some()
            && self
                .store
                .discard_unopened_session(id)
                .await
                .map_err(map_session_store_error)?
        {
            // A delegated open only appends to its reserved row. Even an
            // in-flight open activity can no longer create or publish a child.
            return Err(AgentApiError::not_found(
                "unopened external child discarded",
            ));
        }
        if self.execution_liveness(id).await? == workflow::ExecutionLiveness::Running {
            match self.close_through_controller(id, force).await {
                Ok(response) => return Ok(response),
                Err(error) if !force => return Err(error),
                // A controller that does not converge is terminated, so the
                // store close below is the only writer.
                Err(_) => {
                    let _ = self
                        .workflow_handle(id)
                        .terminate(WorkflowTerminateOptions::default())
                        .await;
                }
            }
        } else if !force {
            return Err(workflow::session_execution_stopped_error(id));
        }
        self.force_close_external_in_store(id).await?;
        let current = self.load_session_record(id).await?;
        Ok(SessionCloseResponse {
            session: mutation_view(&current),
        })
    }

    async fn close_through_controller(
        &self,
        id: &SessionId,
        force: bool,
    ) -> Result<SessionCloseResponse, AgentApiError> {
        let token = self
            .submit_core_command(id, CoreAgentCommand::CloseSession { force })
            .await?;
        let deadline = Instant::now() + self.operation_timeout;
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            id.as_str(),
        );
        loop {
            let current = self
                .external_record(id)
                .await?
                .ok_or_else(|| AgentApiError::not_found("session no longer exists"))?;
            if current.lifecycle_status == harness::storage::SessionLifecycleStatus::Closed {
                return Ok(SessionCloseResponse {
                    session: mutation_view(&current),
                });
            }
            if let Some(status) = self.query_status_optional(id).await? {
                workflow::check_command_status(&status, &token)?;
            }
            if Instant::now() >= deadline {
                return Err(AgentApiError::operation_pending(
                    "external session is closing",
                ));
            }
            store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
        }
    }

    /// Close an external session with no controller running: fold the log,
    /// cancel its open runs, give up on its process and close, in one append
    /// at the folded head. Nothing is left to tell the runs' waiters, so this
    /// tells them, and it tries to stop the recorded process.
    async fn force_close_external_in_store(&self, id: &SessionId) -> Result<(), AgentApiError> {
        let state = crate::external_log::fold(self.store.as_ref(), id)
            .await
            .map_err(log_error)?;
        let Some(binding) = state.binding.clone() else {
            if self
                .store
                .discard_unopened_session(id)
                .await
                .map_err(map_session_store_error)?
            {
                return Err(AgentApiError::not_found(
                    "unopened external session discarded",
                ));
            }
            return Err(AgentApiError::conflict(format!(
                "external session opened while it was being discarded: {id}"
            )));
        };
        if !state.closed {
            // The active run's open transcript items exist only in its import
            // state. Commit them first, as the controller's own close does,
            // so the cancellation does not drop them.
            let mut head = state.head.clone();
            if let (Some(run), Some(instance)) = (&state.active, &state.instance) {
                let sealed = crate::worker::seal_open_items(
                    self.store.as_ref(),
                    self.store.as_ref(),
                    temporal_workflow::ExternalSealRequest {
                        session_id: id.clone(),
                        instance_id: instance.id.clone(),
                        run_id: run.id,
                        expected_head: head.clone(),
                        observed_at_ms: now_ms()?.max(0) as u64,
                    },
                )
                .await
                .map_err(|error| {
                    AgentApiError::internal(format!(
                        "could not commit the active run's open transcript items: {error:?}"
                    ))
                })?;
                head = sealed.head;
            }
            let mut events = Vec::new();
            let mut cancelled = Vec::new();
            if let Some(run) = &state.active {
                events.extend(state.pending_interactions_of(run.id).map(|interaction| {
                    ExternalEvent::InteractionExpired {
                        run_id: run.id,
                        interaction_id: interaction.to_owned(),
                    }
                }));
            }
            for run in state.active.iter().chain(&state.queued) {
                events.push(ExternalEvent::RunCancelled { run_id: run.id });
                cancelled.push(run);
            }
            if let Some(instance_id) = state.live_instance() {
                events.push(ExternalEvent::InstanceLost {
                    instance_id: instance_id.to_owned(),
                    reason: FORCE_CLOSE_REASON.into(),
                });
            }
            events.push(ExternalEvent::Closed {});
            let observed_at_ms = now_ms()?.max(0) as u64;
            let appended = self
                .store
                .append(harness::storage::AppendSessionEvents {
                    session_id: id.clone(),
                    expected_head: head,
                    events: events
                        .iter()
                        .map(|event| event.uncommitted(observed_at_ms))
                        .collect::<Result<_, _>>()
                        .map_err(|e| AgentApiError::internal(e.to_string()))?,
                })
                .await
                .map_err(map_session_store_error)?;
            for (entry, event) in appended.entries.iter().zip(&events) {
                let ExternalEvent::RunCancelled { run_id } = event else {
                    continue;
                };
                let Some(run) = cancelled.iter().find(|run| run.id == *run_id) else {
                    continue;
                };
                for intent in &run.notify {
                    self.notify_external_terminal(id, entry.position.seq, *run_id, intent)
                        .await;
                }
            }
        }
        if let Some(instance) = &state.instance {
            self.stop_external_instance(&binding.environment_id, &instance.id)
                .await;
        }
        Ok(())
    }

    async fn notify_external_terminal(
        &self,
        id: &SessionId,
        seq: harness::EventSeq,
        run_id: u64,
        intent: &harness::RunTerminalNotifyIntent,
    ) {
        let envelope = harness::EmissionEnvelope::run_terminal(
            self.universe_id(),
            id.clone(),
            seq,
            intent.token.clone(),
            RunId::new(run_id),
            harness::RunStatus::Cancelled,
            None,
            None,
        );
        let signalled = self
            .client
            .get_workflow_handle::<AgentSessionWorkflow>(intent.holder_workflow_id.clone())
            .signal(
                AgentSessionWorkflow::deliver_emission,
                temporal_workflow::emission_signal_input(&envelope),
                WorkflowSignalOptions::default(),
            )
            .await;
        if let Err(error) = signalled
            && !matches!(error, WorkflowInteractionError::NotFound(_))
        {
            tracing::warn!(
                target: "temporal_runtime",
                session_id = %id,
                receiver = %intent.holder_workflow_id,
                error = %error,
                "could not send a run's terminal notification after a force close"
            );
        }
    }

    /// Best effort: an unreachable environment's read lease stops the process.
    async fn stop_external_instance(&self, environment_id: &str, instance_id: &str) {
        let stop = async {
            let environment = ::environments::EnvironmentId::try_new(environment_id)?;
            let record = crate::environments::resolver::EnvironmentResolver::from_pg_store(
                self.store.clone(),
            )
            .with_gateway(self.environment_gateway.clone())
            .resolve_for_connection(&environment, now_ms()?)
            .await?;
            let key = self
                .environment_gateway
                .route_key(self.store.config().universe_id, &record);
            let (client, _) = environment_client::DataClient::connect_initialized(
                &self.environment_gateway.endpoint(&key),
                self.environment_gateway
                    .connect_options(FORCE_CLOSE_USER_AGENT)
                    .with_request_timeout(FORCE_CLOSE_STOP_BUDGET),
            )
            .await?;
            let stopped = client
                .stop_agent(&environment_protocol::data::agent::StopAgentParams {
                    instance_id: environment_protocol::ids::AgentInstanceId::new(instance_id)?,
                })
                .await;
            let _ = client.close().await;
            stopped?;
            anyhow::Ok(())
        };
        let outcome = tokio::time::timeout(FORCE_CLOSE_STOP_BUDGET, stop).await;
        let error = match outcome {
            Ok(Ok(())) => return,
            Ok(Err(error)) => error.to_string(),
            Err(_) => "timed out".to_owned(),
        };
        tracing::warn!(
            target: "temporal_runtime",
            environment_id,
            instance_id,
            %error,
            "could not stop the agent process of a force-closed external session"
        );
    }

    pub(super) async fn decide_external_approvals(
        &self,
        record: &SessionRecord,
        run_id: RunId,
        inputs: Vec<ApprovalDecisionInput>,
    ) -> Result<RunApprovalsDecideResponse, AgentApiError> {
        let id = &record.session_id;
        let decided_by = self.requested_by()?;
        let mut seen = BTreeSet::new();
        let deadline = Instant::now() + self.operation_timeout;
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            id.as_str(),
        );
        let mut results = Vec::new();
        let mut run = self
            .external_run(record, run_id)
            .await?
            .summary(self.store.as_ref())
            .await?;
        for input in inputs {
            let approval_id = match ApprovalId::try_new(input.approval_id.clone()) {
                Ok(id) => id,
                Err(e) => {
                    results.push(approval_decision_failure(
                        input.approval_id,
                        ApprovalDecisionFailureKind::InvalidId,
                        e.to_string(),
                    ));
                    continue;
                }
            };
            if !seen.insert(approval_id.clone()) {
                results.push(approval_decision_failure(
                    input.approval_id,
                    ApprovalDecisionFailureKind::Duplicate,
                    "duplicate decision",
                ));
                continue;
            }
            if let Err(error) = harness::validate_note(input.note.as_deref()) {
                results.push(approval_decision_failure(
                    input.approval_id,
                    ApprovalDecisionFailureKind::InvalidNote,
                    error.message(),
                ));
                continue;
            }
            if !run
                .pending_approvals
                .iter()
                .any(|p| p.approval_id == input.approval_id)
            {
                let entries = self
                    .external_run_entries(id, run_id.as_u64() + 1, 1)
                    .await?;
                let kind = match permission_outcome(&entries, &input.approval_id)? {
                    Some(PermissionResolution::Decided(_)) => {
                        ApprovalDecisionFailureKind::AlreadyDecided
                    }
                    Some(PermissionResolution::Expired) => ApprovalDecisionFailureKind::Cancelled,
                    None => ApprovalDecisionFailureKind::Unknown,
                };
                results.push(approval_decision_failure(
                    input.approval_id,
                    kind,
                    "permission is not pending on this run",
                ));
                continue;
            }
            let decision = match input.decision {
                ApprovalDecisionKind::Approve => harness::ApprovalDecision::Approved,
                ApprovalDecisionKind::Reject => harness::ApprovalDecision::Rejected,
            };
            let token = self
                .submit_core_command(
                    id,
                    CoreAgentCommand::DecideApproval(harness::ApprovalDecisionCommand {
                        approval_id: approval_id.clone(),
                        run_id,
                        decision,
                        note: input.note,
                        decided_by: decided_by.clone(),
                        response: None,
                    }),
                )
                .await?;
            let outcome = loop {
                if let Some(status) = self.query_status_optional(id).await?
                    && let Err(e) = workflow::check_command_status(&status, &token)
                {
                    break if matches!(
                        e.kind,
                        AgentApiErrorKind::Rejected
                            | AgentApiErrorKind::InvalidRequest
                            | AgentApiErrorKind::SessionCapabilityUnavailable
                    ) {
                        Ok(ApprovalDecisionOutcome::Rejected(e.message))
                    } else {
                        Err(e)
                    };
                }
                let entries = self
                    .external_run_entries(id, run_id.as_u64() + 1, 1)
                    .await?;
                if let Some(terminal) = permission_outcome(&entries, &input.approval_id)? {
                    break Ok(match terminal {
                        PermissionResolution::Decided(applied) if applied == decision => {
                            ApprovalDecisionOutcome::Decided
                        }
                        PermissionResolution::Decided(_) => {
                            ApprovalDecisionOutcome::AlreadyTerminal(
                                ApprovalDecisionFailureKind::AlreadyDecided,
                            )
                        }
                        PermissionResolution::Expired => ApprovalDecisionOutcome::AlreadyTerminal(
                            ApprovalDecisionFailureKind::Cancelled,
                        ),
                    });
                }
                if Instant::now() >= deadline {
                    break Err(AgentApiError::operation_pending(
                        "external permission decision is pending",
                    ));
                }
                store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
            };
            results.push(approval_decision_result(approval_id.as_str(), outcome));
            run = self
                .external_run(record, run_id)
                .await?
                .summary(self.store.as_ref())
                .await?;
        }
        Ok(RunApprovalsDecideResponse { results, run })
    }
}

enum PermissionResolution {
    Decided(harness::ApprovalDecision),
    Expired,
}
fn permission_outcome(
    entries: &[harness::storage::StoredSessionEntry],
    approval_id: &str,
) -> Result<Option<PermissionResolution>, AgentApiError> {
    for entry in entries.iter().rev().filter(|e| {
        matches!(
            e.event.kind.as_str(),
            harness::external::kind::INTERACTION_DECIDED
                | harness::external::kind::INTERACTION_EXPIRED
        )
    }) {
        match ExternalCodec
            .decode_event(&entry.event)
            .map_err(|e| AgentApiError::internal(e.to_string()))?
        {
            ExternalEvent::InteractionDecided {
                interaction_id,
                decision,
                ..
            } if interaction_id == approval_id => {
                return Ok(Some(PermissionResolution::Decided(decision)));
            }
            ExternalEvent::InteractionExpired { interaction_id, .. }
                if interaction_id == approval_id =>
            {
                return Ok(Some(PermissionResolution::Expired));
            }
            _ => {}
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn published_controls_preserve_driver_ids_grouping_and_current_values() {
        let menu = json!([
            {"type":"select","id":"x-agent/tune","name":"Tune","description":"Tune the agent","category":"thought_level","currentValue":"b",
             "options":[{"group":"fast","name":"Fast modes","options":[{"value":"b","name":"Balanced","description":"Balanced mode"}]}]},
            {"type":"boolean","id":"x-agent/hints","name":"Hints","currentValue":false}
        ]);
        let driver: Vec<acp::ConfigOption> = serde_json::from_value(menu.clone()).unwrap();
        let public: Vec<SessionConfigOption> =
            serde_json::from_value(serde_json::to_value(driver).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(public).unwrap(), menu);
    }

    #[test]
    fn config_overrides_round_trip_without_coercion_and_reject_invalid_storage_input() {
        let document = json!({"type": "external", "options": {"a/β": "false", "b": false}});
        let parsed = parse_config(serde_json::from_value(document.clone()).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(external_config_view(parsed)).unwrap(),
            document
        );

        for options in [
            json!({" ": true}),
            json!({"\0": true}),
            json!({"field": "\0"}),
            json!({"field": "x".repeat(acp::MAX_CONFIG_BYTES)}),
        ] {
            let config =
                serde_json::from_value(json!({"type": "external", "options": options})).unwrap();
            assert_eq!(
                parse_config(config).unwrap_err().kind,
                AgentApiErrorKind::InvalidRequest
            );
        }
    }
}
