//! Session creation, recovery, and preparation at the gateway boundary.
use super::*;
use harness::AdmittedDeclaredSessionWorkflowTools;
use temporalio_client::WorkflowIdReusePolicy;

// Only the effects needed to recover and await session creation. Keeping this
// boundary small lets the same recovery logic run against scripted offline I/O.
#[async_trait]
trait SessionLifecycleIo: Sync {
    fn subscribe(&self, _session_id: &SessionId) -> Option<tokio::sync::watch::Receiver<u64>> {
        None
    }
    async fn load(&self, session_id: &SessionId) -> Result<LoadedSession, AgentApiError>;
    async fn is_running(&self, session_id: &SessionId) -> Result<bool, AgentApiError>;
    async fn retry_setup(&self, session_id: &SessionId) -> Result<(), AgentApiError>;
    async fn status(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<AgentSessionStatus>, AgentApiError>;
    async fn stamp_creator(
        &self,
        session_id: &SessionId,
        visibility: Option<Visibility>,
    ) -> Result<(), AgentApiError>;
    async fn force_close(&self, session_id: &SessionId) -> Result<(), AgentApiError>;
    /// Start a new execution for a session whose last one stopped. Losing a race
    /// to another caller's restart is success.
    async fn start_restart(
        &self,
        session_id: &SessionId,
        loaded: &LoadedSession,
    ) -> Result<(), AgentApiError>;
}

#[async_trait]
impl SessionLifecycleIo for GatewayAgentApi {
    fn subscribe(&self, session_id: &SessionId) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        ))
    }
    async fn load(&self, session_id: &SessionId) -> Result<LoadedSession, AgentApiError> {
        self.load_session_state(session_id).await
    }

    async fn is_running(&self, session_id: &SessionId) -> Result<bool, AgentApiError> {
        Ok(self.execution_liveness(session_id).await? == ExecutionLiveness::Running)
    }

    async fn retry_setup(&self, session_id: &SessionId) -> Result<(), AgentApiError> {
        self.workflow_handle(session_id)
            .signal(
                AgentSessionWorkflow::retry_setup,
                (),
                WorkflowSignalOptions::default(),
            )
            .await
            .map_err(map_workflow_interaction_error)
    }

    async fn status(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<AgentSessionStatus>, AgentApiError> {
        self.query_status_optional(session_id).await
    }

    async fn stamp_creator(
        &self,
        session_id: &SessionId,
        visibility: Option<Visibility>,
    ) -> Result<(), AgentApiError> {
        self.record_session_creator(session_id, visibility).await
    }

    async fn force_close(&self, session_id: &SessionId) -> Result<(), AgentApiError> {
        self.force_close_session(session_id).await
    }

    async fn start_restart(
        &self,
        session_id: &SessionId,
        loaded: &LoadedSession,
    ) -> Result<(), AgentApiError> {
        let session_config = loaded.state.lifecycle.config.clone().ok_or_else(|| {
            AgentApiError::internal(format!("session {session_id} has no configuration"))
        })?;
        // The row exists, so the store ignores name, metadata and retention, and the
        // log holds the config and integration. Only a sub-agent's row says what the
        // caller would have passed: it has nobody to ask for approvals.
        let mut args = self.workflow_args(
            session_id.clone(),
            None,
            BTreeMap::new(),
            None,
            session_config,
            None,
            false,
            loaded.record.origin.is_some(),
        );
        args.restart = true;
        let started = self
            .client
            .start_workflow(
                AgentSessionWorkflow::run,
                args,
                WorkflowStartOptions::new(
                    self.task_queue.clone(),
                    self.workflow_id_for(session_id),
                )
                .id_reuse_policy(WorkflowIdReusePolicy::AllowDuplicate)
                .build(),
            )
            .await
            .map_err(map_workflow_start_error);
        match started {
            Err(error) if !matches!(error.kind, AgentApiErrorKind::Conflict) => Err(error),
            _ => {
                self.store
                    .record_execution_failure(session_id, None, None, now_ms()?.max(0) as u64)
                    .await
                    .map_err(map_session_store_error)?;
                Ok(())
            }
        }
    }
}

/// What a start does when an open session's execution turns out to have stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StoppedExecution {
    /// A client retrying its own session/start is asking for that session. A
    /// session with an integration still reports, whatever the retry carried.
    Restart,
    /// The runtime's own callers decide what a dead session means for them, and
    /// their retries must not bring it back behind an operator.
    Report,
}

struct SessionLifecycle<'a, T> {
    io: &'a T,
    operation_timeout: Duration,
    poll_interval: Duration,
    /// The audience a failed setup's creator stamp records.
    visibility: Option<Visibility>,
    /// The caller never learns a server-allocated id, so a failed setup on one
    /// cannot be retried or repaired and must not stay live.
    server_allocated_id: bool,
    stopped_execution: StoppedExecution,
}

impl<T: SessionLifecycleIo> SessionLifecycle<'_, T> {
    async fn recover_existing(
        &self,
        session_id: &SessionId,
        admitted: Option<&AdmittedDeclaredSessionWorkflowTools>,
    ) -> Result<Option<LoadedSession>, AgentApiError> {
        match self.io.load(session_id).await {
            Ok(loaded)
                if matches!(
                    loaded.state.lifecycle.status,
                    CoreAgentStatus::Open | CoreAgentStatus::Closed
                ) =>
            {
                return self
                    .resume(session_id, Some(loaded), admitted)
                    .await
                    .map(Some);
            }
            Ok(_) => {}
            Err(error) if is_not_found(&error) => {}
            Err(error) => return Err(error),
        }
        // Temporal can accept creation before the session row exists.
        if self.io.is_running(session_id).await? {
            return self.resume(session_id, None, admitted).await.map(Some);
        }
        Ok(None)
    }

    async fn recover_conflict(
        &self,
        session_id: &SessionId,
        admitted: Option<&AdmittedDeclaredSessionWorkflowTools>,
    ) -> Result<LoadedSession, AgentApiError> {
        // Preserve the start-conflict boundary: a missing row is still an
        // error here, rather than silently changing the recovery policy.
        let loaded = self.io.load(session_id).await?;
        self.resume(session_id, Some(loaded), admitted).await
    }

    async fn resume(
        &self,
        session_id: &SessionId,
        known: Option<LoadedSession>,
        admitted: Option<&AdmittedDeclaredSessionWorkflowTools>,
    ) -> Result<LoadedSession, AgentApiError> {
        let validate_after_wait = known.is_none();
        let known = match known {
            Some(loaded) => {
                validate_session_integration_retry(&loaded.state, admitted)?;
                if loaded.state.lifecycle.status == CoreAgentStatus::Closed {
                    return Ok(loaded);
                }
                Some(loaded)
            }
            None => None,
        };
        match self.io.retry_setup(session_id).await {
            Ok(()) => {}
            Err(error) if is_not_found(&error) => {
                return match known {
                    Some(loaded) => self.recover_stopped(session_id, loaded, error).await,
                    None => Err(error),
                };
            }
            Err(error) => return Err(error),
        }
        let loaded = self.wait_for_open_session(session_id).await?;
        if validate_after_wait {
            validate_session_integration_retry(&loaded.state, admitted)?;
        }
        Ok(loaded)
    }

    /// An open row's execution would not take a signal. If it is really gone, this
    /// start's policy decides; if it is running, the signal only missed it.
    async fn recover_stopped(
        &self,
        session_id: &SessionId,
        loaded: LoadedSession,
        not_found: AgentApiError,
    ) -> Result<LoadedSession, AgentApiError> {
        if self.io.is_running(session_id).await? {
            return Err(not_found);
        }
        // An integrated session's workflows decide what its death means, so only
        // `session/restart` brings it back. The stored session decides this,
        // because a retry may leave out the integration.
        let integrated = loaded
            .state
            .workflow_tools
            .declared_creation_fingerprint
            .is_some();
        match self.stopped_execution {
            StoppedExecution::Restart if !integrated => self.restart(session_id, &loaded).await,
            StoppedExecution::Restart | StoppedExecution::Report => {
                Err(session_execution_stopped_error(session_id))
            }
        }
    }

    /// Restart on an operator's request. The answer says whether a new execution
    /// started, because one that is running is left alone.
    async fn restart_requested(
        &self,
        session_id: &SessionId,
    ) -> Result<(LoadedSession, bool), AgentApiError> {
        let loaded = self.io.load(session_id).await?;
        if loaded.state.lifecycle.status == CoreAgentStatus::Closed {
            return Err(AgentApiError::rejected(format!(
                "session is not open: {session_id}"
            )));
        }
        if self.io.is_running(session_id).await? {
            return Ok((loaded, false));
        }
        Ok((self.restart(session_id, &loaded).await?, true))
    }

    /// `ready` lives only in workflow state, so the log cannot say that setup finished,
    /// and a restart would mark the session ready without its profile. Runs are refused
    /// until setup finishes, so run history is what proves it did.
    async fn restart(
        &self,
        session_id: &SessionId,
        loaded: &LoadedSession,
    ) -> Result<LoadedSession, AgentApiError> {
        let runs = &loaded.state.runs;
        if runs.active.is_none() && runs.queued.is_empty() && runs.finished.is_empty() {
            return Err(AgentApiError::rejected(format!(
                "session {session_id} has no run history and may never have finished setup, so it \
                 cannot be restarted. Close it with force and start a new one"
            )));
        }
        self.io.start_restart(session_id, loaded).await?;
        self.wait_for_open_session(session_id).await
    }

    async fn wait_for_open_session(
        &self,
        session_id: &SessionId,
    ) -> Result<LoadedSession, AgentApiError> {
        let started = Instant::now();
        let mut changes = self.io.subscribe(session_id);
        loop {
            if started.elapsed() > self.operation_timeout {
                return Err(AgentApiError::operation_pending(format!(
                    "agent session has not opened yet and can still open: {session_id}"
                )));
            }
            if let Some(status) = self.io.status(session_id).await? {
                if let Some(error) = status.setup_error {
                    self.settle_failed_setup(session_id).await;
                    return Err(error);
                }
                if let Some(error) = status.fatal_error {
                    return Err(AgentApiError::internal(error));
                }
                if status.ready {
                    return self.io.load(session_id).await;
                }
            }
            match &mut changes {
                Some(changes) => {
                    store_pg::changes::wait_for_change(changes, self.poll_interval).await
                }
                None => tokio::time::sleep(self.poll_interval).await,
            }
        }
    }

    /// A client-supplied id keeps its retry path, stamped so the caller can see
    /// and close the session it holds. A server-allocated one leaves nothing
    /// live behind. Either step failing must not replace the setup error the
    /// caller is about to hear.
    async fn settle_failed_setup(&self, session_id: &SessionId) {
        if let Err(error) = self.io.stamp_creator(session_id, self.visibility).await {
            tracing::warn!(%session_id, %error, "failed to stamp a session whose setup failed");
        }
        if self.server_allocated_id
            && let Err(error) = self.io.force_close(session_id).await
        {
            tracing::warn!(%session_id, %error, "failed to close a session whose setup failed");
        }
    }
}

impl GatewayAgentApi {
    fn allocate_session_id(engine: Option<&SessionEngineInput>) -> SessionId {
        let prefix = match engine {
            Some(SessionEngineInput::External { .. }) => "session_ext_",
            _ => "session_",
        };
        SessionId::new(format!("{prefix}{}", uuid::Uuid::new_v4().simple()))
    }

    #[allow(clippy::too_many_arguments)]
    fn workflow_args(
        &self,
        session_id: SessionId,
        display_name: Option<String>,
        metadata: BTreeMap<String, String>,
        delete_after_close_ms: Option<u64>,
        session_config: SessionConfig,
        workflow_tools: Option<DeclaredSessionWorkflowTools>,
        close_on_terminal: bool,
        auto_reject_approvals: bool,
    ) -> AgentSessionArgs {
        AgentSessionArgs {
            setup: None,
            universe_id: self.universe_id(),
            session_id,
            display_name_source: authorization::session_name_source(display_name.as_deref()),
            display_name,
            metadata,
            delete_after_close_ms,
            session_config,
            workflow_tools,
            continue_as_new_history_threshold: self.continue_as_new_history_threshold,
            close_on_terminal,
            auto_reject_approvals,
            restart: false,
            continuation_state: None,
        }
    }

    /// Sub-agent child creation: the child's store row already
    /// exists with its origin (the execution's reservation); this opens its
    /// workflow with the pinned profile applied.
    pub(crate) async fn start_session_for_subagent(
        &self,
        session_id: &SessionId,
        profile: ProfileSource,
    ) -> Result<(), AgentApiError> {
        self.start_session_internal(
            SessionStartParams {
                engine: None,
                metadata: Default::default(),
                session_id: Some(session_id.as_str().to_owned()),
                display_name: None,
                config: None,
                profile: Some(profile),
                // Delegated children inherit their retention root and never
                // apply a profile's root-session default.
                delete_after_close_ms: Some(None),
                access: None,
                integration: None,
            },
            false,
            true,
            None,
            StoppedExecution::Report,
        )
        .await?;
        Ok(())
    }

    /// Open the external workflow for an already-reserved delegated child. An
    /// empty reservation is not a public retry of an already-opened session.
    pub(crate) async fn start_external_session_for_subagent(
        &self,
        session_id: &SessionId,
        target: &harness::SubagentExternalConfig,
        working_directory: Option<&str>,
    ) -> Result<(), AgentApiError> {
        self.authorize_method(METHOD_SESSION_START, None).await?;
        self.authorize_method(
            METHOD_SESSION_CONFIG_PUT,
            Some(ResourceRef::Session(session_id.to_string())),
        )
        .await?;
        let record = self.load_session_record(session_id).await?;
        let origin = record
            .origin
            .as_ref()
            .ok_or_else(|| AgentApiError::conflict("missing external child reservation"))?;
        let same_target = matches!(
            &origin.agent,
            harness::storage::SubagentOriginAgent::External { external } if external == target
        );
        if record.engine != harness::storage::SessionEngine::External || !same_target {
            return Err(AgentApiError::conflict(
                "mismatched external child reservation",
            ));
        }
        if record.head.is_some() {
            self.retry_external_session(
                &record,
                Some(&SessionEngineInput::External {
                    environment_id: target.environment_id.clone(),
                    agent_id: target.agent_id.clone(),
                    cwd: working_directory.map(str::to_owned),
                }),
                None,
                StoppedExecution::Report,
            )
            .await?;
        } else {
            self.require_current_delegation_grant(origin).await?;
            let environment = harness::EnvironmentId::try_new(target.environment_id.clone())
                .map_err(|e| AgentApiError::invalid_request(e.to_string()))?;
            let mut args = temporal_workflow::ExternalSessionArgs::new(
                self.universe_id(),
                session_id.clone(),
                environment,
                target.agent_id.clone(),
                working_directory.map(str::to_owned),
            );
            args.parent_session_id = Some(origin.parent_session_id.clone());
            self.create_external_session(args, None, StoppedExecution::Report)
                .await?;
        }
        Ok(())
    }

    /// Cancellation is scoped to one assignment, even when the same child
    /// is already running a newer one. Preparation may have lost its reply
    /// after submission, so recover the admitted run from the stable key.
    pub(crate) async fn cancel_subagent_submission(
        &self,
        session_id: &SessionId,
        submission: &SubmissionId,
    ) -> Result<(), AgentApiError> {
        let record = self.load_session_record(session_id).await?;
        if record.lifecycle_status != harness::storage::SessionLifecycleStatus::Open {
            return Ok(());
        }
        let run_id = if record.engine == harness::storage::SessionEngine::External {
            match self
                .store
                .external_run_submission(session_id, submission)
                .await
                .map_err(map_session_store_error)?
            {
                None => None,
                Some(entry) => {
                    let event = harness::external::ExternalCodec
                        .decode_event(&entry.event)
                        .map_err(|e| AgentApiError::internal(e.to_string()))?;
                    let harness::external::ExternalEvent::RunAccepted { run_id, .. } = event else {
                        return Err(AgentApiError::internal(
                            "external submission has no accepted run",
                        ));
                    };
                    Some(RunId::new(run_id))
                }
            }
        } else {
            let loaded = self.load_core_state(record).await?;
            let runs = &loaded.state.runs;
            runs.active
                .as_ref()
                .filter(|run| run.submission_id.as_ref() == Some(submission))
                .map(|run| run.run_id)
                .or_else(|| {
                    runs.queued
                        .iter()
                        .find(|run| run.submission_id.as_ref() == Some(submission))
                        .map(|run| run.run_id)
                })
        };
        let Some(run_id) = run_id else {
            return Ok(());
        };
        match self
            .cancel_run(RunCancelParams {
                session_id: session_id.to_string(),
                run_id: api_run_id(run_id),
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.kind == AgentApiErrorKind::Rejected => {
                let status = self
                    .project_run_summary_by_id(session_id, run_id)
                    .await?
                    .status;
                if matches!(
                    status,
                    api::RunStatus::Completed | api::RunStatus::Failed | api::RunStatus::Cancelled
                ) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Trusted in-process workflow-plugin entry point. The main API exposes
    /// the same immutable target and completion vocabulary through wire DTOs.
    pub async fn start_integrated_session_for_workflow_with_profile(
        &self,
        session_id: &SessionId,
        close_on_terminal: bool,
        profile: Option<ProfileSource>,
        workflow_tools: DeclaredSessionWorkflowTools,
    ) -> Result<(), AgentApiError> {
        self.start_session_internal(
            SessionStartParams {
                engine: None,
                metadata: Default::default(),
                session_id: Some(session_id.as_str().to_owned()),
                display_name: None,
                config: None,
                profile,
                delete_after_close_ms: None,
                access: None,
                integration: None,
            },
            close_on_terminal,
            false,
            Some(workflow_tools),
            StoppedExecution::Report,
        )
        .await?;
        Ok(())
    }

    /// Bring back a session whose execution stopped, on an operator's request.
    pub(super) async fn restart_session_from_log(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionRestartResponse, AgentApiError> {
        let lifecycle = SessionLifecycle {
            io: self,
            operation_timeout: self.operation_timeout,
            poll_interval: self.poll_interval,
            visibility: None,
            server_allocated_id: false,
            stopped_execution: StoppedExecution::Restart,
        };
        let (loaded, restarted) = lifecycle.restart_requested(session_id).await?;
        Ok(SessionRestartResponse {
            session: self.session_mutation_view(&loaded),
            restarted,
        })
    }

    pub(super) async fn start_session_internal(
        &self,
        params: SessionStartParams,
        close_on_terminal: bool,
        auto_reject_approvals: bool,
        trusted_workflow_tools: Option<DeclaredSessionWorkflowTools>,
        stopped_execution: StoppedExecution,
    ) -> Result<SessionStartResponse, AgentApiError> {
        self.authorize_method(METHOD_SESSION_START, None).await?;
        let SessionStartParams {
            engine,
            session_id,
            display_name,
            metadata,
            config,
            profile,
            delete_after_close_ms,
            access,
            // The public start already turned this into `trusted_workflow_tools`.
            integration: _,
        } = params;
        validate_caller_metadata(&metadata)?;
        if let Some(display_name) = &display_name {
            input::reject_nul("displayName", display_name)?;
        }
        let workflow_tools = trusted_workflow_tools;
        let client_supplied_id = session_id.is_some();
        let session_id = match session_id {
            Some(session_id) => {
                // System workflow ids share the `{universe}/…` namespace
                // with sessions; their segments are reserved.
                if let Some(prefix) = ::bots::ids::RESERVED_SESSION_ID_PREFIXES
                    .iter()
                    .find(|prefix| session_id.starts_with(*prefix))
                {
                    return Err(AgentApiError::invalid_request(format!(
                        "session id prefix `{prefix}` is reserved for system workflows"
                    )));
                }
                SessionId::try_new(session_id).map_err(|error| {
                    AgentApiError::invalid_request(format!("invalid session id: {error}"))
                })?
            }
            None => Self::allocate_session_id(engine.as_ref()),
        };
        // Bot sessions and delegated children are the runtime's to create.
        if self.current_controller().is_none()
            && ["bot:v1:", temporal_workflow::SUBAGENT_SESSION_ID_PREFIX]
                .iter()
                .any(|prefix| session_id.as_str().starts_with(prefix))
        {
            return Err(AgentApiError::forbidden());
        }
        // Creating a new session uses CreateSession above. Retrying a named
        // session also needs authority over the existing row.
        if self.current_controller().is_some() {
            let target = ResourceRef::Session(session_id.as_str().to_owned());
            if self.target_access(&target).await?.is_some() {
                self.authorize_method(METHOD_SESSION_CONFIG_PUT, Some(target))
                    .await?;
            }
        }
        let visibility = access.and_then(|access| access.visibility);
        let admitted = workflow_tools
            .as_ref()
            .map(|declaration| {
                declaration.admit(self.universe_id()).map_err(|error| {
                    AgentApiError::invalid_request(format!("invalid session integration: {error}"))
                })
            })
            .transpose()?;
        let lifecycle = SessionLifecycle {
            io: self,
            operation_timeout: self.operation_timeout,
            poll_interval: self.poll_interval,
            visibility,
            server_allocated_id: !client_supplied_id,
            stopped_execution,
        };
        if self
            .store
            .session_is_deleted(session_id.as_str())
            .await
            .map_err(map_session_store_error)?
        {
            return Err(AgentApiError::not_found(format!(
                "session not found: {session_id}"
            )));
        }
        if client_supplied_id
            && let Some(record) = self
                .store
                .load_session(&session_id)
                .await
                .map_err(map_session_store_error)?
        {
            if record.engine == harness::storage::SessionEngine::External {
                if matches!(config, Some(SessionConfigDocument::Core(_))) {
                    return Err(external::config_engine_mismatch());
                }
                if admitted.is_some() {
                    return Err(AgentApiError::conflict(
                        "external session has no lifecycle integration",
                    ));
                }
                return self
                    .retry_external_session(&record, engine.as_ref(), visibility, stopped_execution)
                    .await;
            }
            if matches!(engine, Some(SessionEngineInput::External { .. })) {
                return Err(AgentApiError::conflict(
                    "session already uses the core engine",
                ));
            }
        }
        if let Some(SessionEngineInput::External {
            environment_id,
            agent_id,
            cwd,
        }) = engine
        {
            if profile.is_some() || admitted.is_some() || close_on_terminal || auto_reject_approvals
            {
                return Err(AgentApiError::new(
                    AgentApiErrorKind::SessionCapabilityUnavailable,
                    "external sessions do not support Lightspeed profiles or lifecycle integrations",
                ));
            }
            let delete_after_close_ms = delete_after_close_ms.flatten();
            validate_delete_after_close_ms(delete_after_close_ms)?;
            let target = harness::EnvironmentId::try_new(environment_id)
                .map_err(|e| AgentApiError::invalid_request(e.to_string()))?;
            let mut args = temporal_workflow::ExternalSessionArgs::new(
                self.universe_id(),
                session_id,
                target,
                agent_id,
                cwd,
            );
            args.options = match config {
                Some(SessionConfigDocument::External(config)) => external::parse_config(config)?,
                Some(SessionConfigDocument::Core(_)) => {
                    return Err(external::config_engine_mismatch());
                }
                None => BTreeMap::new(),
            };
            args.display_name_source = authorization::session_name_source(display_name.as_deref());
            args.display_name = display_name;
            args.metadata = metadata;
            args.delete_after_close_ms = delete_after_close_ms;
            return self
                .create_external_session(args, visibility, stopped_execution)
                .await;
        }
        let config = config
            .map(|document| {
                document
                    .into_core()
                    .ok_or_else(external::config_engine_mismatch)
            })
            .transpose()?;
        // Recover the original intent before resolving a mutable named profile.
        if client_supplied_id
            && let Some(loaded) = lifecycle
                .recover_existing(&session_id, admitted.as_ref())
                .await?
        {
            self.record_session_creator(&session_id, visibility).await?;
            return Ok(self.session_start_response(&loaded));
        }
        let resolved_profile = match profile {
            Some(source) => Some(self.resolve_profile_source(source).await?),
            None => None,
        };
        let effective_metadata = profiles::merge_profile_start_metadata(
            resolved_profile.as_ref().map(|profile| &profile.metadata),
            metadata,
        );
        validate_caller_metadata(&effective_metadata)?;
        let effective_delete_after_close_ms = profiles::merge_profile_start_retention(
            resolved_profile
                .as_ref()
                .and_then(|profile| profile.retention.as_ref())
                .map(|retention| retention.delete_after_close_ms),
            delete_after_close_ms,
        );
        validate_delete_after_close_ms(effective_delete_after_close_ms)?;
        // Explicit features replace the profile's whole, so they are all the
        // caller's own; anything else in the document came from a profile.
        let request_names_features = config
            .as_ref()
            .is_some_and(|config| config.features.is_some());
        let start_config = Self::merge_profile_start_config(
            resolved_profile
                .as_ref()
                .and_then(|profile| profile.config.clone()),
            config,
        );
        let session_config = self
            .session_config_for_start(start_config, request_names_features)
            .await?;
        let setup_environment = profiles::default_environment_id(&session_config.features)?;

        if let Some(admitted) = admitted.as_ref() {
            self.validate_session_integration_materialization(&session_config, admitted)
                .await?;
        }
        let mut args = self.workflow_args(
            session_id.clone(),
            display_name,
            effective_metadata,
            effective_delete_after_close_ms,
            session_config,
            workflow_tools,
            close_on_terminal,
            auto_reject_approvals,
        );
        args.setup = match resolved_profile.as_ref() {
            Some(profile) => {
                let mut intent = Self::profile_intent(profile, None)?;
                intent.environment = setup_environment;
                Some(intent)
            }
            None => setup_environment.map(|environment| temporal_workflow::SessionProfileIntent {
                config: None,
                instructions: None,
                environment: Some(environment),
            }),
        };
        self.refresh_input_blob_grace(&args).await?;
        let started = self
            .client
            .start_workflow(
                AgentSessionWorkflow::run,
                args,
                WorkflowStartOptions::new(
                    self.task_queue.clone(),
                    self.workflow_id_for(&session_id),
                )
                .build(),
            )
            .await
            .map_err(map_workflow_start_error);
        match started {
            Ok(_) => {}
            Err(error)
                if matches!(error.kind, AgentApiErrorKind::Conflict) && client_supplied_id =>
            {
                let loaded = lifecycle
                    .recover_conflict(&session_id, admitted.as_ref())
                    .await?;
                self.record_session_creator(&session_id, visibility).await?;
                return Ok(self.session_start_response(&loaded));
            }
            Err(error) => return Err(error),
        }
        let loaded = lifecycle.wait_for_open_session(&session_id).await?;
        validate_session_integration_retry(&loaded.state, admitted.as_ref())?;
        // The workflow created the row; the stamp is first-wins, so a retry
        // keeps the audience the session was created with.
        self.record_session_creator(&session_id, visibility).await?;
        Ok(self.session_start_response(&loaded))
    }

    fn session_start_response(&self, loaded: &LoadedSession) -> SessionStartResponse {
        SessionStartResponse {
            session: self.session_mutation_view(loaded),
        }
    }

    async fn validate_session_integration_materialization(
        &self,
        session_config: &SessionConfig,
        admitted: &AdmittedDeclaredSessionWorkflowTools,
    ) -> Result<(), AgentApiError> {
        for binding in &admitted.bindings {
            validate_workflow_tool_definition_documents(self.store.as_ref(), &binding.definition)
                .await
                .map_err(|error| {
                    AgentApiError::invalid_request(format!(
                        "invalid workflow tool {} documents: {error}",
                        binding.definition.workflow_tool_id
                    ))
                })?;
            if let WorkflowToolCompletion::Joined {
                reply_schema_ref: Some(reply_schema_ref),
                ..
            }
            | WorkflowToolCompletion::Promises {
                reply_schema_ref: Some(reply_schema_ref),
                ..
            } = &binding.completion
            {
                validate_workflow_tool_reply_schema(self.store.as_ref(), reply_schema_ref)
                    .await
                    .map_err(|error| {
                        AgentApiError::invalid_request(format!(
                            "invalid workflow tool {} reply schema: {error}",
                            binding.definition.workflow_tool_id
                        ))
                    })?;
            }
            if let WorkflowToolTarget::Start { start } = &binding.target {
                self.validate_workflow_tool_start_recipe(
                    &binding.definition.workflow_tool_id,
                    start,
                )
                .await?;
            }
        }

        let materialized_bindings = admitted
            .bindings
            .iter()
            .filter(|binding| !is_core_environment_job_binding(binding))
            .collect::<Vec<_>>();

        let mut config = Self::session_toolset_config(session_config, false, false);
        config.session_rename = true;
        enable_concurrency_for_workflow_tools(&mut config, materialized_bindings.iter().copied());
        let mut toolset = register_toolset(&config).map_err(|error| {
            AgentApiError::invalid_request(format!("build session tools: {error}"))
        })?;
        register_workflow_tools(&mut toolset, materialized_bindings.iter().copied()).map_err(
            |error| {
                AgentApiError::invalid_request(format!("materialize workflow tool tools: {error}"))
            },
        )?;
        let inventory = self
            .preparation_service()
            .mcp_inventory(&session_config.features)
            .await?;
        if let Some(colliding) = materialized_bindings
            .iter()
            .copied()
            .map(|binding| &binding.definition.tool.id)
            .find(|tool_name| inventory.tools.contains_key(*tool_name))
        {
            return Err(AgentApiError::invalid_request(format!(
                "workflow tool tool name {colliding} collides with a remote MCP tool"
            )));
        }
        Ok(())
    }

    async fn validate_workflow_tool_start_recipe(
        &self,
        tool_id: &WorkflowToolId,
        start: &WorkflowStartRef,
    ) -> Result<(), AgentApiError> {
        let recipe_bytes = self
            .store
            .read_bytes(&start.recipe_ref)
            .await
            .map_err(|error| {
                AgentApiError::invalid_request(format!(
                    "invalid workflow tool {tool_id} start recipe: {error}"
                ))
            })?;
        let observed = temporal_workflow::workflow_tool_recipe_fingerprint(&recipe_bytes);
        if observed != start.recipe_fingerprint {
            return Err(AgentApiError::invalid_request(format!(
                "invalid workflow tool {tool_id} start recipe fingerprint: admitted {} observed {observed}",
                start.recipe_fingerprint
            )));
        }
        if start.recipe_format != temporal_workflow::WORKFLOW_TOOL_RECIPE_FORMAT_V1 {
            return Err(AgentApiError::invalid_request(format!(
                "invalid workflow tool {tool_id} start recipe format {}",
                start.recipe_format
            )));
        }
        let recipe: temporal_workflow::WorkflowToolRecipeV1 = serde_json::from_slice(&recipe_bytes)
            .map_err(|error| {
                AgentApiError::invalid_request(format!(
                    "invalid workflow tool {tool_id} start recipe v1: {error}"
                ))
            })?;
        if recipe.workflow_type.is_empty() || recipe.task_queue.is_empty() {
            return Err(AgentApiError::invalid_request(format!(
                "invalid workflow tool {tool_id} start recipe v1: workflowType and taskQueue are required"
            )));
        }
        Ok(())
    }

    pub(super) async fn prepare_session_operation(
        &self,
        session_id: &SessionId,
        operation: temporal_workflow::SessionOperation,
    ) -> Result<api::ProfileApplySummary, AgentApiError> {
        let request = temporal_workflow::SessionOperationRequest {
            operation_id: format!("prepare_{}", uuid::Uuid::new_v4().simple()),
            submitted_at_ms: u64::try_from(now_ms()?)
                .map_err(|error| AgentApiError::internal(error.to_string()))?,
            operation,
        };
        let receipt = request
            .receipt()
            .map_err(|error| AgentApiError::internal(error.to_string()))?;
        self.refresh_input_blob_grace(&request).await?;
        match self
            .workflow_handle(session_id)
            .signal(
                AgentSessionWorkflow::prepare_session,
                request.clone(),
                WorkflowSignalOptions::default(),
            )
            .await
        {
            Ok(()) => {}
            Err(WorkflowInteractionError::NotFound(_)) => {
                return Err(self
                    .classify_workflow_interaction_not_found(session_id)
                    .await);
            }
            Err(error) => return Err(map_workflow_interaction_error(error)),
        }
        let started = Instant::now();
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        );
        loop {
            if started.elapsed() > self.operation_timeout {
                return Err(AgentApiError::operation_pending(format!(
                    "session preparation has not finished yet and can still apply: {}",
                    request.operation_id
                )));
            }
            let outcome = self
                .workflow_handle(session_id)
                .query(
                    AgentSessionWorkflow::operation_outcome,
                    receipt.clone(),
                    WorkflowQueryOptions::default(),
                )
                .await
                .map_err(map_workflow_query_error)?
                .outcome?;
            if let Some(outcome) = outcome {
                return outcome.result;
            }
            if let Some(status) = self.query_status_optional(session_id).await? {
                if let Some(error) = status.setup_error {
                    return Err(error);
                }
                if let Some(error) = status.fatal_error {
                    return Err(AgentApiError::internal(error));
                }
            }
            store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
        }
    }
}

fn validate_session_integration_retry(
    state: &harness::CoreAgentState,
    admitted: Option<&AdmittedDeclaredSessionWorkflowTools>,
) -> Result<(), AgentApiError> {
    let Some(admitted) = admitted else {
        return Ok(());
    };
    match (
        state.workflow_tools.session_universe_id,
        state
            .workflow_tools
            .declared_creation_fingerprint
            .as_deref(),
    ) {
        (Some(actual_universe), Some(actual))
            if actual_universe == admitted.session_universe_id
                && actual == admitted.creation_fingerprint =>
        {
            Ok(())
        }
        (Some(_), Some(_)) => Err(AgentApiError::conflict(
            "session integration conflicts with durable creation state: its controller, a receiver or a tool differs",
        )),
        _ => Err(AgentApiError::conflict(
            "existing session has no integration and cannot gain one",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, sync::Mutex};

    #[test]
    fn allocated_session_ids_distinguish_external_sessions() {
        let external = SessionEngineInput::External {
            environment_id: "devbox".into(),
            agent_id: "codex".into(),
            cwd: None,
        };
        for (engine, prefix) in [
            (None, "session_"),
            (Some(&SessionEngineInput::Core), "session_"),
            (Some(&external), "session_ext_"),
        ] {
            let session_id = GatewayAgentApi::allocate_session_id(engine);
            let suffix = session_id.as_str().strip_prefix(prefix).unwrap();
            uuid::Uuid::parse_str(suffix).expect("a UUID follows the session prefix");
        }
    }

    enum Step {
        Load(Result<Box<LoadedSession>, AgentApiError>),
        Running(Result<bool, AgentApiError>),
        Retry(Result<(), AgentApiError>),
        Status(Result<Option<Box<AgentSessionStatus>>, AgentApiError>),
        Stamp(Result<(), AgentApiError>),
        ForceClose(Result<(), AgentApiError>),
        StartRestart(Result<(), AgentApiError>),
    }

    struct ScriptedIo(Mutex<VecDeque<Step>>);

    impl ScriptedIo {
        fn new(steps: impl IntoIterator<Item = Step>) -> Self {
            Self(Mutex::new(steps.into_iter().collect()))
        }

        fn next(&self) -> Step {
            self.0
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected lifecycle I/O")
        }

        fn assert_drained(&self) {
            assert!(
                self.0.lock().unwrap().is_empty(),
                "expected lifecycle I/O was not performed"
            );
        }

        fn lifecycle(&self) -> SessionLifecycle<'_, Self> {
            SessionLifecycle {
                io: self,
                operation_timeout: Duration::from_secs(5),
                poll_interval: Duration::ZERO,
                visibility: None,
                server_allocated_id: false,
                stopped_execution: StoppedExecution::Report,
            }
        }

        fn restarting(&self) -> SessionLifecycle<'_, Self> {
            SessionLifecycle {
                stopped_execution: StoppedExecution::Restart,
                ..self.lifecycle()
            }
        }
    }

    #[async_trait]
    impl SessionLifecycleIo for ScriptedIo {
        async fn load(&self, _: &SessionId) -> Result<LoadedSession, AgentApiError> {
            let Step::Load(result) = self.next() else {
                panic!("expected load");
            };
            result.map(|loaded| *loaded)
        }
        async fn is_running(&self, _: &SessionId) -> Result<bool, AgentApiError> {
            let Step::Running(result) = self.next() else {
                panic!("expected describe");
            };
            result
        }
        async fn retry_setup(&self, _: &SessionId) -> Result<(), AgentApiError> {
            let Step::Retry(result) = self.next() else {
                panic!("expected retry signal");
            };
            result
        }
        async fn status(&self, _: &SessionId) -> Result<Option<AgentSessionStatus>, AgentApiError> {
            let Step::Status(result) = self.next() else {
                panic!("expected status query");
            };
            result.map(|status| status.map(|status| *status))
        }
        async fn stamp_creator(
            &self,
            _: &SessionId,
            _: Option<Visibility>,
        ) -> Result<(), AgentApiError> {
            let Step::Stamp(result) = self.next() else {
                panic!("expected creator stamp");
            };
            result
        }
        async fn force_close(&self, _: &SessionId) -> Result<(), AgentApiError> {
            let Step::ForceClose(result) = self.next() else {
                panic!("expected force close");
            };
            result
        }
        async fn start_restart(
            &self,
            _: &SessionId,
            _: &LoadedSession,
        ) -> Result<(), AgentApiError> {
            let Step::StartRestart(result) = self.next() else {
                panic!("expected restart");
            };
            result
        }
    }

    fn admitted() -> AdmittedDeclaredSessionWorkflowTools {
        DeclaredSessionWorkflowTools::v1(None, Vec::new())
            .admit(uuid::Uuid::from_u128(1))
            .unwrap()
    }

    fn loaded(status: CoreAgentStatus, revision: u64, declared: bool) -> Box<LoadedSession> {
        let session_id = SessionId::new("session-lifecycle");
        let mut state = harness::CoreAgentState::new();
        state.lifecycle.status = status;
        state.lifecycle.config_revision = revision;
        if declared {
            let admitted = admitted();
            state.workflow_tools.session_universe_id = Some(admitted.session_universe_id);
            state.workflow_tools.declared_creation_fingerprint =
                Some(admitted.creation_fingerprint);
        }
        Box::new(LoadedSession {
            state,
            record: harness::storage::SessionRecord {
                engine: Default::default(),
                revision: 1,
                summary: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                metadata: BTreeMap::new(),
                lifecycle_status: Default::default(),
                closed_at_seq: None,
                closed_at_ms: None,
                activity: Default::default(),
                retention_root_session_id: session_id,
                delete_after_close_ms: None,
                delete_at_ms: None,
                lifecycle_controlled: declared,
                head: None,
                source_session_id: None,
                source_seq: None,
                origin: None,
                created_at_ms: 0,
                updated_at_ms: 0,
            },
        })
    }

    fn status(ready: bool) -> Box<AgentSessionStatus> {
        Box::new(AgentSessionStatus {
            session_id: "session-lifecycle".into(),
            initialized: true,
            ready,
            setup_error: None,
            pending_admissions: 0,
            pending_submission_ids: Vec::new(),
            pending_tool_batch_unparks: 0,
            active_waits: 0,
            pending_emissions: 0,
            active_run: None,
            queued_runs: Vec::new(),
            finished_runs: Vec::new(),
            admission_failures: Vec::new(),
            fatal_error: None,
            last_warning: None,
            bootstrap_failed: false,
        })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stored_sessions_validate_before_retry_and_reuse_the_loaded_response_state() {
        let session_id = SessionId::new("session-lifecycle");
        for closed in [false, true] {
            for declared_matches in [false, true] {
                let initial_status = if closed {
                    CoreAgentStatus::Closed
                } else {
                    CoreAgentStatus::Open
                };
                let mut steps = vec![Step::Load(Ok(loaded(initial_status, 1, declared_matches)))];
                if declared_matches && !closed {
                    steps.extend([
                        Step::Retry(Ok(())),
                        Step::Status(Ok(Some(status(true)))),
                        Step::Load(Ok(loaded(CoreAgentStatus::Open, 2, true))),
                    ]);
                }
                let io = ScriptedIo::new(steps);
                let result = io
                    .lifecycle()
                    .recover_existing(&session_id, Some(&admitted()))
                    .await;
                if declared_matches {
                    let loaded = result.unwrap().expect("recovered session");
                    assert_eq!(
                        loaded.state.lifecycle.config_revision,
                        if closed { 1 } else { 2 }
                    );
                } else {
                    assert_eq!(
                        result.err().expect("mismatch").kind,
                        AgentApiErrorKind::Conflict
                    );
                }
                io.assert_drained();
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn running_workflow_recovers_without_fresh_creation_and_validates_after_readiness() {
        let session_id = SessionId::new("session-lifecycle");
        for row_exists in [false, true] {
            for declared_matches in [false, true] {
                let initial = if row_exists {
                    Ok(loaded(CoreAgentStatus::New, 0, false))
                } else {
                    Err(AgentApiError::not_found("not yet stored"))
                };
                let io = ScriptedIo::new([
                    Step::Load(initial),
                    Step::Running(Ok(true)),
                    Step::Retry(Ok(())),
                    Step::Status(Ok(None)),
                    Step::Status(Ok(Some(status(false)))),
                    Step::Status(Ok(Some(status(true)))),
                    Step::Load(Ok(loaded(CoreAgentStatus::Open, 7, declared_matches))),
                ]);
                // The recovered value makes the caller return before profile resolution.
                let result = io
                    .lifecycle()
                    .recover_existing(&session_id, Some(&admitted()))
                    .await;
                if declared_matches {
                    assert_eq!(
                        result
                            .unwrap()
                            .expect("recovered original intent")
                            .state
                            .lifecycle
                            .config_revision,
                        7
                    );
                } else {
                    assert_eq!(
                        result.err().expect("mismatch after setup").kind,
                        AgentApiErrorKind::Conflict
                    );
                }
                io.assert_drained();
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_or_new_sessions_without_a_running_workflow_continue_to_creation() {
        for initial in [
            Err(AgentApiError::not_found("missing")),
            Ok(loaded(CoreAgentStatus::New, 0, false)),
        ] {
            let io = ScriptedIo::new([Step::Load(initial), Step::Running(Ok(false))]);
            assert!(
                io.lifecycle()
                    .recover_existing(&SessionId::new("session-lifecycle"), None)
                    .await
                    .unwrap()
                    .is_none()
            );
            io.assert_drained();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_start_conflicts_recover_stored_sessions_but_preserve_missing_row_errors() {
        let session_id = SessionId::new("session-lifecycle");
        for closed in [false, true] {
            let initial_status = if closed {
                CoreAgentStatus::Closed
            } else {
                CoreAgentStatus::Open
            };
            let mut steps = vec![Step::Load(Ok(loaded(initial_status, 1, true)))];
            if !closed {
                steps.extend([
                    Step::Retry(Ok(())),
                    Step::Status(Ok(Some(status(true)))),
                    Step::Load(Ok(loaded(CoreAgentStatus::Open, 2, true))),
                ]);
            }
            let io = ScriptedIo::new(steps);
            let recovered = io
                .lifecycle()
                .recover_conflict(&session_id, Some(&admitted()))
                .await
                .unwrap();
            assert_eq!(
                recovered.state.lifecycle.config_revision,
                if closed { 1 } else { 2 }
            );
            io.assert_drained();
        }
        let missing = AgentApiError::not_found("row not yet stored");
        let io = ScriptedIo::new([Step::Load(Err(missing.clone()))]);
        assert_eq!(
            io.lifecycle()
                .recover_conflict(&session_id, None)
                .await
                .err()
                .unwrap(),
            missing
        );
        io.assert_drained();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn readiness_checks_errors_before_ready_and_loads_only_once_after_success() {
        let session_id = SessionId::new("session-lifecycle");
        let setup_error = AgentApiError::invalid_request("setup failed");
        let mut setup = status(true);
        setup.setup_error = Some(setup_error.clone());
        setup.fatal_error = Some("secondary error".into());
        let mut failed = status(true);
        failed.fatal_error = Some("workflow failed".into());
        for (steps, expected) in [
            (
                vec![Step::Status(Ok(Some(setup))), Step::Stamp(Ok(()))],
                setup_error,
            ),
            (
                vec![Step::Status(Ok(Some(failed)))],
                AgentApiError::internal("workflow failed"),
            ),
            (
                vec![Step::Status(Err(AgentApiError::not_found("query failed")))],
                AgentApiError::not_found("query failed"),
            ),
        ] {
            let io = ScriptedIo::new(steps);
            assert_eq!(
                io.lifecycle()
                    .wait_for_open_session(&session_id)
                    .await
                    .err()
                    .unwrap(),
                expected
            );
            io.assert_drained();
        }
        // A warning describes something the session survived: it neither fails
        // nor delays the wait.
        let mut warned = status(true);
        warned.last_warning = Some("unauthorized producer".into());
        let io = ScriptedIo::new([
            Step::Status(Ok(Some(warned))),
            Step::Load(Ok(loaded(CoreAgentStatus::Open, 9, false))),
        ]);
        io.lifecycle()
            .wait_for_open_session(&session_id)
            .await
            .expect("a warning is not a failure");
        io.assert_drained();
        let io = ScriptedIo::new([
            Step::Status(Ok(Some(status(true)))),
            Step::Load(Ok(loaded(CoreAgentStatus::Open, 9, false))),
        ]);
        assert_eq!(
            io.lifecycle()
                .wait_for_open_session(&session_id)
                .await
                .unwrap()
                .state
                .lifecycle
                .config_revision,
            9
        );
        io.assert_drained();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_setup_on_a_server_allocated_id_leaves_nothing_live() {
        let session_id = SessionId::new("session-lifecycle");
        let setup_error = AgentApiError::invalid_request("the real reason");
        let failed = || {
            let mut failed = status(false);
            failed.setup_error = Some(setup_error.clone());
            Step::Status(Ok(Some(failed)))
        };

        let io = ScriptedIo::new([failed(), Step::Stamp(Ok(())), Step::ForceClose(Ok(()))]);
        let mut lifecycle = io.lifecycle();
        lifecycle.server_allocated_id = true;
        assert_eq!(
            lifecycle.wait_for_open_session(&session_id).await.err(),
            Some(setup_error.clone())
        );
        io.assert_drained();

        // Neither step failing replaces the reason the caller hears.
        let outage = AgentApiError::internal("outage");
        let io = ScriptedIo::new([
            failed(),
            Step::Stamp(Err(outage.clone())),
            Step::ForceClose(Err(outage)),
        ]);
        let mut lifecycle = io.lifecycle();
        lifecycle.server_allocated_id = true;
        assert_eq!(
            lifecycle.wait_for_open_session(&session_id).await.err(),
            Some(setup_error.clone())
        );
        io.assert_drained();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_setup_on_a_client_supplied_id_is_stamped_and_stays_retryable() {
        let session_id = SessionId::new("session-lifecycle");
        let setup_error = AgentApiError::invalid_request("the real reason");
        let mut failed = status(false);
        failed.setup_error = Some(setup_error.clone());
        let io = ScriptedIo::new([
            Step::Load(Ok(loaded(CoreAgentStatus::Open, 1, false))),
            Step::Retry(Ok(())),
            Step::Status(Ok(Some(failed))),
            Step::Stamp(Ok(())),
        ]);
        assert_eq!(
            io.lifecycle()
                .recover_existing(&session_id, None)
                .await
                .err(),
            Some(setup_error)
        );
        io.assert_drained();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recovery_propagates_load_describe_and_signal_errors_without_further_io() {
        let error = AgentApiError::internal("unavailable");
        for steps in [
            vec![Step::Load(Err(error.clone()))],
            vec![
                Step::Load(Err(AgentApiError::not_found("missing"))),
                Step::Running(Err(error.clone())),
            ],
            vec![
                Step::Load(Ok(loaded(CoreAgentStatus::Open, 1, false))),
                Step::Retry(Err(error.clone())),
            ],
        ] {
            let io = ScriptedIo::new(steps);
            assert_eq!(
                io.lifecycle()
                    .recover_existing(&SessionId::new("session-lifecycle"), None)
                    .await
                    .err()
                    .unwrap(),
                error
            );
            io.assert_drained();
        }
    }

    fn with_run_history(mut loaded: Box<LoadedSession>) -> Box<LoadedSession> {
        loaded.state.runs.finished.push(harness::RunRecord {
            run_id: harness::RunId::new(1),
            status: harness::RunStatus::Completed,
            submission_id: None,
            submission_digest: 0,
            source: harness::RunSource::Input { input: Vec::new() },
            first_seq: harness::EventSeq::new(1),
            terminal_seq: harness::EventSeq::new(2),
            accepted_at_ms: 0,
            started_at_ms: None,
            finished_at_ms: 0,
            usage: None,
            output: None,
            failure: None,
            notify_on_terminal: Vec::new(),
        });
        loaded
    }

    fn signal_not_found() -> AgentApiError {
        AgentApiError::not_found("agent workflow not found")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_retried_start_brings_back_a_session_whose_execution_stopped() {
        let session_id = SessionId::new("session-lifecycle");
        let io = ScriptedIo::new([
            Step::Load(Ok(with_run_history(loaded(
                CoreAgentStatus::Open,
                3,
                false,
            )))),
            Step::Retry(Err(signal_not_found())),
            Step::Running(Ok(false)),
            Step::StartRestart(Ok(())),
            Step::Status(Ok(Some(status(true)))),
            Step::Load(Ok(with_run_history(loaded(
                CoreAgentStatus::Open,
                4,
                false,
            )))),
        ]);
        let recovered = io
            .restarting()
            .recover_existing(&session_id, None)
            .await
            .unwrap()
            .expect("recovered");
        assert_eq!(recovered.state.lifecycle.config_revision, 4);
        io.assert_drained();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_integrated_path_reports_a_stopped_execution_and_never_restarts() {
        let session_id = SessionId::new("session-lifecycle");
        let io = ScriptedIo::new([
            Step::Load(Ok(with_run_history(loaded(CoreAgentStatus::Open, 3, true)))),
            Step::Retry(Err(signal_not_found())),
            Step::Running(Ok(false)),
        ]);
        let error = io
            .lifecycle()
            .recover_existing(&session_id, Some(&admitted()))
            .await
            .err()
            .expect("reported");
        assert_eq!(error.kind, AgentApiErrorKind::SessionExecutionStopped);
        io.assert_drained();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_retry_without_its_integration_does_not_restart_an_integrated_session() {
        let session_id = SessionId::new("session-lifecycle");
        let io = ScriptedIo::new([
            Step::Load(Ok(with_run_history(loaded(CoreAgentStatus::Open, 3, true)))),
            Step::Retry(Err(signal_not_found())),
            Step::Running(Ok(false)),
        ]);
        let error = io
            .restarting()
            .recover_existing(&session_id, None)
            .await
            .err()
            .expect("reported");
        assert_eq!(error.kind, AgentApiErrorKind::SessionExecutionStopped);
        io.assert_drained();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_signal_that_missed_a_running_execution_restarts_nothing() {
        let session_id = SessionId::new("session-lifecycle");
        let io = ScriptedIo::new([
            Step::Load(Ok(with_run_history(loaded(
                CoreAgentStatus::Open,
                3,
                false,
            )))),
            Step::Retry(Err(signal_not_found())),
            Step::Running(Ok(true)),
        ]);
        let error = io
            .restarting()
            .recover_existing(&session_id, None)
            .await
            .err()
            .expect("still not found");
        assert_eq!(error.kind, AgentApiErrorKind::NotFound);
        io.assert_drained();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_session_with_no_run_history_is_not_restarted() {
        let session_id = SessionId::new("session-lifecycle");
        let io = ScriptedIo::new([
            Step::Load(Ok(loaded(CoreAgentStatus::Open, 3, false))),
            Step::Retry(Err(signal_not_found())),
            Step::Running(Ok(false)),
        ]);
        let error = io
            .restarting()
            .recover_existing(&session_id, None)
            .await
            .err()
            .expect("refused");
        assert_eq!(error.kind, AgentApiErrorKind::Rejected);
        assert!(error.message.contains("no run history"), "{error}");
        io.assert_drained();

        let io = ScriptedIo::new([
            Step::Load(Ok(loaded(CoreAgentStatus::New, 0, false))),
            Step::Running(Ok(false)),
        ]);
        let error = io
            .restarting()
            .restart_requested(&session_id)
            .await
            .err()
            .expect("refused");
        assert_eq!(error.kind, AgentApiErrorKind::Rejected);
        io.assert_drained();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_operator_restart_says_what_it_did() {
        let session_id = SessionId::new("session-lifecycle");
        let io = ScriptedIo::new([
            Step::Load(Ok(with_run_history(loaded(CoreAgentStatus::Open, 3, true)))),
            Step::Running(Ok(false)),
            Step::StartRestart(Ok(())),
            Step::Status(Ok(Some(status(true)))),
            Step::Load(Ok(with_run_history(loaded(CoreAgentStatus::Open, 3, true)))),
        ]);
        let (_, restarted) = io
            .restarting()
            .restart_requested(&session_id)
            .await
            .unwrap();
        assert!(restarted);
        io.assert_drained();

        let io = ScriptedIo::new([
            Step::Load(Ok(with_run_history(loaded(CoreAgentStatus::Open, 3, true)))),
            Step::Running(Ok(true)),
        ]);
        let (_, restarted) = io
            .restarting()
            .restart_requested(&session_id)
            .await
            .unwrap();
        assert!(!restarted);
        io.assert_drained();

        let io = ScriptedIo::new([Step::Load(Ok(with_run_history(loaded(
            CoreAgentStatus::Closed,
            3,
            true,
        ))))]);
        let error = io
            .restarting()
            .restart_requested(&session_id)
            .await
            .err()
            .expect("refused");
        assert_eq!(error.kind, AgentApiErrorKind::Rejected);
        io.assert_drained();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn readiness_timeout_does_not_load_session_state() {
        // At most one query if the first elapsed-time reading is exactly zero.
        let io = ScriptedIo::new([Step::Status(Ok(None))]);
        let lifecycle = SessionLifecycle {
            io: &io,
            operation_timeout: Duration::ZERO,
            poll_interval: Duration::from_millis(1),
            visibility: None,
            server_allocated_id: false,
            stopped_execution: StoppedExecution::Report,
        };
        let error = lifecycle
            .wait_for_open_session(&SessionId::new("session-lifecycle"))
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind, AgentApiErrorKind::OperationPending);
        assert!(error.message.contains("agent session has not opened yet"));
    }
    #[test]
    fn integrated_session_retry_requires_the_durable_creation_fingerprint() {
        let universe_id = uuid::Uuid::from_u128(1);
        let declaration = harness::DeclaredSessionWorkflowTools::v1(
            Some(harness::WorkflowEndpointRef {
                workflow_id: "global controller/work-1".to_owned(),
                workflow_kind: "agent_work".to_owned(),
            }),
            Vec::new(),
        );
        let admitted = declaration.admit(universe_id).expect("admit");
        let mut state = harness::CoreAgentState::new();
        state.workflow_tools.session_universe_id = Some(universe_id);
        state.workflow_tools.declared_creation_fingerprint = Some(
            declaration
                .creation_fingerprint(universe_id)
                .expect("creation fingerprint"),
        );
        validate_session_integration_retry(&state, Some(&admitted)).expect("matching retry");

        let conflicting = harness::DeclaredSessionWorkflowTools::v1(
            Some(harness::WorkflowEndpointRef {
                workflow_id: "another controller".to_owned(),
                workflow_kind: "agent_work".to_owned(),
            }),
            Vec::new(),
        );
        assert_eq!(
            validate_session_integration_retry(
                &state,
                Some(&conflicting.admit(universe_id).unwrap())
            )
            .expect_err("conflicting retry")
            .kind,
            AgentApiErrorKind::Conflict
        );
        assert_eq!(
            validate_session_integration_retry(&harness::CoreAgentState::new(), Some(&admitted))
                .expect_err("a session without an integration cannot gain one")
                .kind,
            AgentApiErrorKind::Conflict
        );
    }
}
