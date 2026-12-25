//! Gateway operations shared by sessions whose agent is supervised by envd.
use super::steering::SteeringInput;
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

#[derive(Debug, PartialEq, Eq)]
enum ExternalReceipt {
    Dispatched,
    Acknowledged,
    Enqueued(RunId),
}

fn steering_receipt(
    event: &ExternalEvent,
    target: RunId,
    input: &SteeringInput,
    submission: &SubmissionId,
) -> Result<ExternalReceipt, AgentApiError> {
    // A queued request carries only the run IDs. Its reserved key identifies
    // the immutable source even after the queue entry has been consumed.
    let matches = |run_id: u64, key: &SubmissionId, original: &[ContextEntryInput]| {
        run_id == target.as_u64()
            && key == submission
            && match input {
                SteeringInput::Queued(id) => key == &harness::queued_steering_submission_id(*id),
                SteeringInput::Items(items) => items == original,
            }
    };
    match event {
        ExternalEvent::SteeringAccepted {
            run_id,
            submission_id,
            input: original,
            ..
        } if matches(*run_id, submission_id, original) => Ok(ExternalReceipt::Acknowledged),
        ExternalEvent::CommandDispatched {
            run_id: Some(run_id),
            submission_id: Some(key),
            steering_input: Some(original),
            ..
        } if matches(*run_id, key, original) => Ok(ExternalReceipt::Dispatched),
        ExternalEvent::RunAccepted {
            steering_target: Some(original),
            run_id,
            source: harness::RunSource::Input { input: accepted },
            notify_on_terminal,
            ..
        } if *original == target
            && matches!(input, SteeringInput::Items(items) if accepted == items)
            && notify_on_terminal.is_empty() =>
        {
            Ok(ExternalReceipt::Enqueued(RunId::new(*run_id)))
        }
        _ => Err(duplicate_submission_error(submission)),
    }
}

fn unconfirmed_conversion(target: RunId, source: RunId) -> AgentApiError {
    // The UI retries OperationPending. Once an injection may have reached
    // the agent we can neither repeat it nor promise that it will settle.
    AgentApiError::conflict(format!(
        "The external agent did not confirm steering {} with {}. Delivery is unknown. The queued message may still run separately.",
        api_run_id(target),
        api_run_id(source)
    ))
}

fn queued_dispatch_failure(
    failures: &[AgentAdmissionFailure],
    submission: &SubmissionId,
    target: RunId,
    source: RunId,
) -> Option<AgentApiError> {
    // The workflow keys only post-dispatch outcomes by submission. Earlier
    // refusals are token-only, so a retry can recover the driver's answer
    // even if its own signal has not been processed or it sent none.
    let failure = failures
        .iter()
        .rev()
        .find(|failure| failure.submission_id.as_ref() == Some(submission))?;
    let error = failure.api_error();
    Some(if error.kind == AgentApiErrorKind::OperationPending {
        unconfirmed_conversion(target, source)
    } else {
        error
    })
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
        environment_protocol::ids::ServerName::new(&args.agent_id)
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

    pub(super) async fn external_run_entries(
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
        let pending_interactions = self.external_open_interactions(&record).await?;
        let view = SessionView {
            engine: api::SessionEngine::External,
            external_agent_id: record.summary.external_agent_id,
            external_cwd: record.summary.external_cwd,
            supports_steering: record.summary.external_supports_steering,
            id: mutation.id,
            display_name: record.display_name,
            display_name_source: record
                .display_name_source
                .map(api_projection::display_name_source_to_api),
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
            pending_interactions,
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
            Some(value) => caller_submission_id(value)?,
            None => self.allocate_submission_id(),
        };
        let request = harness::RunRequestCommand {
            submission_id: Some(submission.clone()),
            source,
            run_config: RunConfig::default(),
            model_facts: Default::default(),
            notify_on_terminal: notify,
            requested_by: self.requested_by()?,
        };
        let run = self
            .admit_external_run(record, submission, request, delegated_assignment)
            .await?;
        Ok(RunStartResponse { run })
    }

    async fn admit_external_run(
        &self,
        record: &SessionRecord,
        submission: SubmissionId,
        request: harness::RunRequestCommand,
        delegated_assignment: bool,
    ) -> Result<RunSummaryView, AgentApiError> {
        let session_id = &record.session_id;
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        );
        let mut signal: Option<(String, Instant)> = None;
        loop {
            // Validate even after signalling. A concurrent submission with the
            // same ID can win before this command reaches the workflow.
            if let Some((event, _)) = self.external_submission(session_id, &submission).await? {
                let ExternalEvent::RunAccepted {
                    run_id,
                    source,
                    notify_on_terminal,
                    steering_target,
                    ..
                } = event
                else {
                    return Err(duplicate_submission_error(&submission));
                };
                if !source.matches_request(&request.source)
                    || notify_on_terminal != request.notify_on_terminal
                    || steering_target != request.run_config.steering_target
                {
                    return Err(duplicate_submission_error(&submission));
                }
                return self
                    .project_run_summary_by_id(session_id, RunId::new(run_id))
                    .await;
            }
            if let Some((token, started)) = &signal {
                if started.elapsed() >= self.operation_timeout {
                    return Err(workflow::run_start_pending_error(&submission));
                }
                if let Some(status) = self.query_status_optional(session_id).await? {
                    workflow::check_command_status(&status, token)?;
                }
                store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
            } else {
                require_open(record)?;
                if delegated_assignment {
                    let origin = record.origin.as_ref().ok_or_else(|| {
                        AgentApiError::conflict("missing external child reservation")
                    })?;
                    self.require_current_delegation_grant(origin).await?;
                }
                let token = self
                    .submit_core_command(session_id, CoreAgentCommand::RequestRun(request.clone()))
                    .await?;
                signal = Some((token, Instant::now()));
            }
        }
    }

    async fn external_submission(
        &self,
        session_id: &SessionId,
        submission: &SubmissionId,
    ) -> Result<Option<(ExternalEvent, harness::EventSeq)>, AgentApiError> {
        let Some(entry) = self
            .store
            .external_submission_event(session_id, submission)
            .await
            .map_err(map_session_store_error)?
        else {
            return Ok(None);
        };
        let event = ExternalCodec
            .decode_event(&entry.event)
            .map_err(|e| AgentApiError::internal(e.to_string()))?;
        Ok(Some((event, entry.position.seq)))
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
        params: &RunSteerParams,
        submission_id: SubmissionId,
        queued_run_id: Option<RunId>,
    ) -> Result<RunSteerResponse, AgentApiError> {
        let session_id = &record.session_id;
        let input = match queued_run_id {
            Some(id) => SteeringInput::Queued(id),
            None => SteeringInput::Items(self.external_text_input(&params.items).await?),
        };
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        );
        let mut current = record.clone();
        let mut run = self.external_run(record, run_id).await?;
        let mut token: Option<String> = None;
        let mut waiting_for_ack = false;
        let deadline = Instant::now() + self.operation_timeout;
        loop {
            let query = token.is_some() || (waiting_for_ack && queued_run_id.is_some());
            let status = if query {
                self.query_status_optional(session_id).await
            } else {
                Ok(None)
            };
            if token.is_some() || waiting_for_ack {
                current = self.load_session_record(session_id).await?;
                if current.summary.active_external_run_id != Some(run_id.as_u64()) {
                    run = self.external_run(&current, run_id).await?;
                }
            }
            // Once the log proves the target finished, no new dispatch can
            // land on it. Check for a racing dispatch or ack *after* that read.
            let terminal = matches!(
                run.status,
                api::RunStatus::Completed | api::RunStatus::Failed | api::RunStatus::Cancelled
            );
            if let Some((event, seq)) = self.external_submission(session_id, &submission_id).await?
            {
                match steering_receipt(&event, run_id, &input, &submission_id)? {
                    ExternalReceipt::Acknowledged => {
                        return Ok(RunSteerResponse {
                            steering_id: Some(api_steering_id(harness::SteeringId::new(
                                seq.as_u64(),
                            ))),
                            run: self.project_run_summary_by_id(session_id, run_id).await?,
                        });
                    }
                    ExternalReceipt::Enqueued(accepted) => {
                        return Ok(RunSteerResponse {
                            steering_id: None,
                            run: self.project_run_summary_by_id(session_id, accepted).await?,
                        });
                    }
                    ExternalReceipt::Dispatched => waiting_for_ack = true,
                }
            }
            if waiting_for_ack && let Some(source) = queued_run_id {
                if !query {
                    // A retry found the dispatch. Query once before classifying it,
                    // then check the log again in case an ACK raced the query.
                    continue;
                }
                if let Ok(Some(status)) = &status
                    && let Some(error) = queued_dispatch_failure(
                        &status.admission_failures,
                        &submission_id,
                        run_id,
                        source,
                    )
                {
                    return Err(error);
                }
                if terminal
                    || current.lifecycle_status != harness::storage::SessionLifecycleStatus::Open
                    || Instant::now() >= deadline
                    || matches!(&status, Ok(Some(status)) if status.fatal_error.is_some())
                {
                    return Err(unconfirmed_conversion(run_id, source));
                }
                store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
                continue;
            }
            if token.is_some() || waiting_for_ack {
                if Instant::now() >= deadline {
                    return Err(input.pending_error(run_id, &submission_id));
                }
                if let Some(token) = &token {
                    match status {
                        Ok(Some(status)) => {
                            workflow::check_steering_status(&status, token, terminal)?
                        }
                        Ok(None) => {}
                        Err(error) if error.kind == AgentApiErrorKind::Internal => {
                            return Err(input.pending_error(run_id, &submission_id));
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            if waiting_for_ack {
                // A retry can observe the dispatch before the agent responds.
                // Wait for that response without signalling a second injection.
                if terminal
                    || current.lifecycle_status != harness::storage::SessionLifecycleStatus::Open
                {
                    let mut error = AgentApiError::operation_pending(format!(
                        "external steering delivery to {} is unconfirmed; retry with submission id {submission_id}",
                        api_run_id(run_id)
                    ));
                    error.submission_id = Some(submission_id.as_str().to_owned());
                    return Err(error);
                }
                store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
                continue;
            }
            require_open(&current)?;
            if terminal
                && params.enqueue_if_finished
                && let SteeringInput::Items(input) = input
            {
                let request = harness::RunRequestCommand {
                    submission_id: Some(submission_id.clone()),
                    source: harness::RunRequestSource::Input { input },
                    run_config: RunConfig {
                        steering_target: Some(run_id),
                        ..Default::default()
                    },
                    model_facts: Default::default(),
                    notify_on_terminal: vec![],
                    requested_by: self.requested_by()?,
                };
                let run = self
                    .admit_external_run(&current, submission_id, request, false)
                    .await?;
                return Ok(RunSteerResponse {
                    steering_id: None,
                    run,
                });
            }
            if !matches!(run.status, api::RunStatus::Running | api::RunStatus::Parked)
                || current.summary.active_external_run_id != Some(run_id.as_u64())
            {
                return Err(AgentApiError::rejected(format!(
                    "external run is not active for steering: {}",
                    api_run_id(run_id)
                )));
            }
            if token.is_some() {
                store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
            } else {
                if !current.summary.external_supports_steering {
                    return Err(AgentApiError::new(
                        AgentApiErrorKind::SessionCapabilityUnavailable,
                        "this external agent does not advertise live steering",
                    ));
                }
                token = Some(
                    self.submit_core_command(
                        session_id,
                        input.command(run_id, &submission_id, self.requested_by()?),
                    )
                    .await?,
                );
            }
        }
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
        let was_queued = run.status == api::RunStatus::Queued;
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
            // The conversion itself cancels the queued source in the ACK
            // append. That cancellation cannot confirm this competing request.
            if was_queued
                && run.status == api::RunStatus::Cancelled
                && matches!(
                    self.external_submission(
                        &record.session_id,
                        &harness::queued_steering_submission_id(run_id)
                    )
                    .await?,
                    Some((ExternalEvent::SteeringAccepted { .. }, _))
                )
            {
                return Err(AgentApiError::conflict(
                    "queued run was consumed by steering",
                ));
            }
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
                .stop_server(&environment_protocol::data::server::StopServerParams {
                    instance_id: environment_protocol::ids::ServerInstanceId::new(instance_id)?,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn steering_receipts_require_the_same_target_and_distinguish_dispatch_from_acceptance() {
        let submission = SubmissionId::new("message");
        let target = RunId::new(1);
        let input = SteeringInput::Items(vec![]);
        let dispatch = ExternalEvent::CommandDispatched {
            run_id: Some(1),
            submission_id: Some(submission.clone()),
            steering_input: Some(vec![]),
            operation_id: "steer".into(),
            instance_id: "peer".into(),
            agent_messages: None,
        };
        let accepted = ExternalEvent::SteeringAccepted {
            run_id: 1,
            submission_id: submission.clone(),
            input: vec![],
            requested_by: None,
        };
        let start = |steering_target| ExternalEvent::RunAccepted {
            run_id: 3,
            steering_target,
            submission_id: Some(submission.clone()),
            source: harness::RunSource::Input { input: vec![] },
            notify_on_terminal: vec![],
            requested_by: None,
        };
        for (event, expected) in [
            (dispatch, ExternalReceipt::Dispatched),
            (accepted, ExternalReceipt::Acknowledged),
            (
                start(Some(target)),
                ExternalReceipt::Enqueued(RunId::new(3)),
            ),
        ] {
            assert_eq!(
                steering_receipt(&event, target, &input, &submission).unwrap(),
                expected
            );
            assert_eq!(
                steering_receipt(&event, RunId::new(2), &input, &submission)
                    .unwrap_err()
                    .kind,
                AgentApiErrorKind::Rejected
            );
        }
        assert_eq!(
            steering_receipt(&start(None), target, &input, &submission)
                .unwrap_err()
                .kind,
            AgentApiErrorKind::Rejected
        );
    }

    #[test]
    fn queued_steering_uses_only_the_two_ids_and_recovers_the_ack() {
        let target = RunId::new(1);
        let source = RunId::new(3);
        let key = harness::queued_steering_submission_id(source);
        let input = SteeringInput::Queued(source);
        assert!(matches!(input.command(target, &key, None),
            CoreAgentCommand::SteerFromQueue { run_id, queued_run_id, .. }
                if run_id == target && queued_run_id == source));
        let original = vec![input::user_message_input(BlobRef::from_bytes(b"stored"))];
        let dispatch = ExternalEvent::CommandDispatched {
            run_id: Some(1),
            submission_id: Some(key.clone()),
            steering_input: Some(original.clone()),
            operation_id: "steer".into(),
            instance_id: "peer".into(),
            agent_messages: None,
        };
        let ack = ExternalEvent::SteeringAccepted {
            run_id: 1,
            submission_id: key.clone(),
            input: original,
            requested_by: None,
        };
        for (event, expected) in [
            (dispatch, ExternalReceipt::Dispatched),
            (ack, ExternalReceipt::Acknowledged),
        ] {
            assert_eq!(steering_receipt(&event, target, &input, &key), Ok(expected));
            assert!(steering_receipt(&event, RunId::new(2), &input, &key).is_err());
            assert!(
                steering_receipt(&event, target, &SteeringInput::Queued(RunId::new(4)), &key)
                    .is_err()
            );
        }
        let fallback = ExternalEvent::RunAccepted {
            run_id: 5,
            steering_target: Some(target),
            submission_id: Some(key.clone()),
            source: harness::RunSource::Input { input: vec![] },
            notify_on_terminal: vec![],
            requested_by: None,
        };
        assert!(steering_receipt(&fallback, target, &input, &key).is_err());
    }

    #[test]
    fn dispatched_queue_retries_report_refusal_or_unknown_delivery_without_looping() {
        let target = RunId::new(1);
        let source = RunId::new(3);
        let key = harness::queued_steering_submission_id(source);
        let failure = |error: AgentApiError| AgentAdmissionFailure {
            submission_id: Some(key.clone()),
            correlation_token: Some("first".into()),
            kind: AgentAdmissionFailureKind::RejectedCommand,
            message: error.message.clone(),
            rejection: None,
            preparation_error: Some(error),
        };
        let refused = AgentApiError::rejected("the agent declined the injection");
        let mut unrelated = failure(AgentApiError::rejected("target no longer active"));
        unrelated.submission_id = None;
        let failures = [failure(refused.clone()), unrelated];
        assert_eq!(
            queued_dispatch_failure(&failures, &key, target, source),
            Some(refused)
        );
        assert_eq!(
            queued_dispatch_failure(&failures[1..], &key, target, source),
            None
        );
        let lost = [failure(AgentApiError::operation_pending(
            "delivery unknown",
        ))];
        let error = queued_dispatch_failure(&lost, &key, target, source).unwrap();
        assert_eq!(error.kind, AgentApiErrorKind::Conflict);
        assert!(error.submission_id.is_none());
    }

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
