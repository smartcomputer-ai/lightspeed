//! Session preparation is serialized with admissions. Only run controls may
//! pass an outstanding observation; derived tools publish at a safe boundary.
use super::preparation_candidate::PreparationCandidate;
use super::*;
use crate::workflows::WorkflowContextExt as _;
use crate::{
    SessionOperation, SessionOperationOutcome, SessionOperationRequest, SessionToolsetPreparation,
    SessionToolsetSource,
};
use api::{AgentApiError, ProfileApplySummary};
use temporalio_sdk::CancellableFuture;

#[derive(Clone, Debug)]
pub(super) enum SessionAdmission {
    Core(AgentAdmission),
    Operation(SessionOperationRequest),
    PreparedRun {
        admission: Box<AgentAdmission>,
        result: Result<Box<SessionToolsetPreparation>, AgentApiError>,
    },
}

impl SessionAdmission {
    pub(super) fn core(&self) -> Option<&AgentAdmission> {
        match self {
            Self::Core(admission) => Some(admission),
            Self::PreparedRun { admission, .. } => Some(admission),
            Self::Operation(_) => None,
        }
    }
    pub(super) fn admissible_during_turn(&self) -> bool {
        match self {
            Self::Core(admission) => admissions::admissible_during_turn(&admission.command),
            // Configuration/profile requests are rejected against active work;
            // explicit reads return the already published catalog.
            Self::Operation(_) | Self::PreparedRun { .. } => true,
        }
    }
}

pub(super) fn activity_options() -> temporalio_sdk::ActivityOptions {
    temporalio_sdk::ActivityOptions::with_close_timeouts(
        temporalio_sdk::ActivityCloseTimeouts::ScheduleAndStartToClose {
            start_to_close: Duration::from_secs(30),
            schedule_to_close: Duration::from_secs(90),
        },
    )
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(
        temporalio_common::protos::temporal::api::common::v1::RetryPolicy {
            maximum_attempts: 3,
            ..Default::default()
        },
    )
    .build()
}

fn control_admission(admission: &SessionAdmission) -> bool {
    admission.core().is_some_and(|admission| {
        admissions::admissible_during_turn(&admission.command)
            && !matches!(admission.command, CoreAgentCommand::RequestRun(_))
    })
}

/// Preparation must not make a slow registry/source read a cancellation lock.
/// Other submissions retain their order until the observation is processed.
pub(super) async fn await_activity<T, F>(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    activity: F,
) -> Result<T, AgentApiError>
where
    F: CancellableFuture<Output = T>,
{
    pin_mut!(activity);
    loop {
        {
            let wait =
                ctx.wait_for_state(|state| state.pending_admissions.iter().any(control_admission));
            pin_mut!(wait);
            futures::select_biased! {
                _ = wait => {},
                result = activity => return Ok(result),
            }
        }
        let controls = ctx.state_mut(|state| {
            let (now, later) = std::mem::take(&mut state.pending_admissions)
                .into_iter()
                .partition(control_admission);
            state.pending_admissions = later;
            now
        });
        for control in controls {
            let SessionAdmission::Core(admission) = control else {
                unreachable!()
            };
            match admit_and_append_command(
                ctx,
                drive,
                admission.command,
                admission.correlation_token,
            )
            .await
            .map_err(|error| AgentApiError::internal(error.to_string()))?
            {
                CommandAdmissionResult::Accepted => {}
                CommandAdmissionResult::Rejected(failure) => record_admission_failure(ctx, failure),
            }
        }
        if drive.state().lifecycle.status != CoreAgentStatus::Open {
            activity.as_ref().get_ref().cancel();
            let _ = activity.await;
            return Err(AgentApiError::rejected("session closed during preparation"));
        }
    }
}

pub(super) fn known_submission(state: &CoreAgentState, command: &CoreAgentCommand) -> bool {
    let CoreAgentCommand::RequestRun(request) = command else {
        return false;
    };
    let Some(id) = &request.submission_id else {
        return false;
    };
    state
        .runs
        .active
        .as_ref()
        .is_some_and(|run| run.submission_id.as_ref() == Some(id))
        || state
            .runs
            .queued
            .iter()
            .any(|run| run.submission_id.as_ref() == Some(id))
        || state
            .runs
            .finished
            .iter()
            .any(|run| run.submission_id.as_ref() == Some(id))
}

pub(super) fn failure(
    command: &CoreAgentCommand,
    correlation_token: Option<String>,
    error: AgentApiError,
) -> AgentAdmissionFailure {
    AgentAdmissionFailure {
        submission_id: drive::command_submission_id(command),
        correlation_token,
        kind: AgentAdmissionFailureKind::RejectedCommand,
        message: error.message.clone(),
        rejection: None,
        preparation_error: Some(error),
    }
}

pub(super) fn preparation_matches(
    prepared: &SessionToolsetPreparation,
    state: &CoreAgentState,
    universe_id: uuid::Uuid,
) -> bool {
    if prepared.source.matches(state) {
        return true;
    }
    // A preceding observation may already have installed these same immutable
    // system bindings. This does not invalidate the desired tool observation.
    let mut source = prepared.source.clone();
    for declaration in &prepared.declarations {
        let Ok(binding) = harness::WorkflowToolBinding::admit(
            universe_id,
            declaration.definition.clone(),
            declaration.target.clone(),
            declaration.completion.clone(),
        ) else {
            return false;
        };
        source
            .system_binding_ids
            .insert(binding.definition.workflow_tool_id.clone());
        source
            .bindings
            .insert(binding.definition.workflow_tool_id.clone(), binding);
    }
    source.matches(state)
}

pub(super) async fn publish_tools(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    prepared: SessionToolsetPreparation,
) -> Result<(), AgentApiError> {
    if harness::tools_frozen(drive.state()) {
        return Err(AgentApiError::conflict(
            "cannot publish tools during a turn or its tool batch",
        ));
    }
    let universe_id = ctx
        .state(|state| state.universe_id)
        .ok_or_else(|| AgentApiError::internal("session universe is missing"))?;
    if !preparation_matches(&prepared, drive.state(), universe_id) {
        return Err(AgentApiError::conflict(
            "tool preparation no longer matches session configuration",
        ));
    }
    for declaration in prepared.declarations {
        apply(
            ctx,
            drive,
            CoreAgentCommand::AdmitSystemWorkflowTool {
                session_universe_id: universe_id,
                declaration,
            },
        )
        .await?;
    }
    let patch = crate::session_toolset_patch(&drive.state().tooling.tools, &prepared.tools);
    if !patch.is_empty() {
        apply(
            ctx,
            drive,
            CoreAgentCommand::PatchTools {
                expected_revision: Some(drive.state().tooling.revision),
                patch,
            },
        )
        .await?;
    }
    if let Some(command) =
        crate::session_mcp_catalog_command(drive.state(), prepared.mcp_catalog.as_ref())
    {
        apply(ctx, drive, command).await?;
    }
    Ok(())
}

pub(super) struct PendingToolset {
    pub prepared: SessionToolsetPreparation,
    pub run_id: harness::RunId,
    pub admission: AgentAdmission,
}

pub(super) async fn publish_pending_tools(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
) -> anyhow::Result<bool> {
    if harness::tools_frozen(drive.state()) {
        return Ok(false);
    }
    let pending = ctx.state_mut(|state| std::mem::take(&mut state.pending_toolsets));
    let changed = !pending.is_empty();
    for pending in pending {
        if drive.state().lifecycle.status != CoreAgentStatus::Open {
            break;
        }
        if let Err(error) = publish_tools(ctx, drive, pending.prepared).await {
            // An accepted run must never execute using an obsolete observation.
            // Reject this submission and cancel its queued work, keeping the
            // session and unrelated runs usable.
            record_admission_failure(
                ctx,
                failure(
                    &pending.admission.command,
                    pending.admission.correlation_token,
                    error,
                ),
            );
            apply(
                ctx,
                drive,
                CoreAgentCommand::CancelRun {
                    requested_by: None,
                    run_id: pending.run_id,
                },
            )
            .await?;
        }
    }
    Ok(changed)
}

pub(super) async fn apply(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    command: CoreAgentCommand,
) -> Result<(), AgentApiError> {
    match admit_and_append_command(ctx, drive, command, None)
        .await
        .map_err(|e| AgentApiError::internal(e.to_string()))?
    {
        CommandAdmissionResult::Accepted => Ok(()),
        CommandAdmissionResult::Rejected(failure) => Err(failure.api_error()),
    }
}

pub(super) async fn process_operation(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    request: SessionOperationRequest,
) -> anyhow::Result<()> {
    let receipt = request.receipt().expect("session operation serialization");
    // Lookup reports both conflicting IDs and expired retries to the caller;
    // neither may execute or create another retained admission failure.
    if !matches!(
        ctx.state(|state| state.operation_outcomes.lookup(&receipt)),
        Ok(None)
    ) {
        return Ok(());
    }
    let result = if !ctx.state(|state| state.ready) {
        Err(AgentApiError::rejected("session setup has not completed"))
    } else {
        execute_operation(ctx, drive, request.operation).await?
    };
    ctx.state_mut(|state| {
        state
            .operation_outcomes
            .insert(SessionOperationOutcome { receipt, result });
    });
    Ok(())
}

pub(super) async fn execute_operation(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    operation: SessionOperation,
) -> anyhow::Result<Result<ProfileApplySummary, AgentApiError>> {
    let prepared = prepare_operation(ctx, drive, operation).await;
    let (candidate, summary) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return Ok(Err(error)),
    };
    let request = match candidate.finish(drive) {
        Ok(request) => request,
        Err(error) => return Ok(Err(error)),
    };
    let appended = drive::append_events(ctx, drive, request.expected_head, request.events).await;
    operation_commit_outcome(appended, summary)
}

/// Storage confirms exact-batch retries after a lost response. A commit failure is
/// not evidence of rejection: propagate it without a receipt. A data rejection is that
/// evidence. Nothing was written and the caller's own configuration is what the store
/// refused, so the caller hears it and the session stays as it was.
fn operation_commit_outcome<T>(
    appended: anyhow::Result<T>,
    summary: ProfileApplySummary,
) -> anyhow::Result<Result<ProfileApplySummary, AgentApiError>> {
    match appended {
        Ok(_) => Ok(Ok(summary)),
        Err(error) if error.is::<errors::StoreDataRejection>() => {
            Ok(Err(AgentApiError::internal(error.to_string())))
        }
        Err(error) => Err(error),
    }
}

async fn prepare_operation(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    operation: SessionOperation,
) -> Result<(PreparationCandidate, ProfileApplySummary), AgentApiError> {
    let mut candidate = PreparationCandidate::new(drive);
    if drive.state().lifecycle.status != CoreAgentStatus::Open {
        return Err(AgentApiError::rejected("session is not open"));
    }
    let busy = drive.state().runs.active.is_some() || !drive.state().runs.queued.is_empty();
    if matches!(operation, SessionOperation::RefreshContext) && busy {
        return Ok((candidate, ProfileApplySummary::default()));
    }
    if busy || drive.state().context.compaction.is_pending() {
        return Err(AgentApiError::rejected(
            "session preparation requires no active or queued work",
        ));
    }
    let mut summary = ProfileApplySummary::default();
    match operation {
        SessionOperation::Configure {
            config,
            expected_revision,
        } => {
            if expected_revision
                .is_some_and(|revision| revision != drive.state().lifecycle.config_revision)
            {
                return Err(AgentApiError::conflict(
                    "session configuration revision changed",
                ));
            }
            configure(ctx, drive, &mut candidate, config, expected_revision).await?;
            summary.config_changed = config_changed(drive, &candidate);
        }
        SessionOperation::ApplyProfile {
            profile,
            expected_config_revision,
            expected_tools_revision,
        } => {
            if expected_config_revision
                .is_some_and(|revision| revision != drive.state().lifecycle.config_revision)
                || expected_tools_revision
                    .is_some_and(|revision| revision != drive.state().tooling.revision)
            {
                return Err(AgentApiError::conflict(
                    "session configuration or tool revision changed",
                ));
            }
            summary = apply_profile(
                ctx,
                drive,
                &mut candidate,
                profile,
                expected_config_revision,
            )
            .await?;
        }
        SessionOperation::ConfigureExternal { .. } | SessionOperation::DiscoverExternalOptions => {
            return Err(AgentApiError::new(
                api::AgentApiErrorKind::SessionCapabilityUnavailable,
                "session uses the Lightspeed engine",
            ));
        }
        SessionOperation::RefreshContext => {}
    }
    let request = admissions::runtime_projection_request(drive.session_id(), candidate.state());
    let commands = admissions::prepare_runtime_projection(ctx, drive, request)
        .await
        .map_err(|error| AgentApiError::internal(error.to_string()))?;
    for command in commands {
        candidate.push(command, workflow_time_ms(ctx))?;
    }
    Ok((candidate, summary))
}

/// Whether the candidate's admitted configuration differs from the live one.
/// Admission can keep what the session already holds where the requested
/// document leaves it out (the standalone compaction policy written into
/// sessions opened before an omitted policy stayed unset), so comparing the
/// request itself would report a change for a replacement the harness admits
/// as a no-op.
fn config_changed(live: &CoreAgentDrive, candidate: &PreparationCandidate) -> bool {
    live.state().lifecycle.config != candidate.state().lifecycle.config
}

async fn configure(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    candidate: &mut PreparationCandidate,
    config: harness::SessionConfig,
    expected_revision: Option<u64>,
) -> Result<(), AgentApiError> {
    // Validate materialization before committing configuration. Registry reads
    // belong to this activity; the harness remains the final state validator.
    let original = SessionToolsetSource::from_state(drive.state()).unwrap();
    let mut source = original.clone();
    source.config = config.clone();
    let activity_ctx = ctx.clone();
    let activity = activity_ctx.execute_activity(
        WorkflowActivities::prepare_session_toolset,
        crate::SessionToolsetRequest {
            source: source.clone(),
            validate_configuration: true,
            run_model: None,
        },
        activity_options(),
    );
    let prepared = await_activity(ctx, drive, activity)
        .await?
        .map_err(|e| AgentApiError::internal(format!("configuration preparation failed: {e}")))??;
    if prepared.source != source || !original.matches(drive.state()) {
        return Err(AgentApiError::conflict(
            "configuration changed during preparation",
        ));
    }
    candidate.tools(
        prepared,
        ctx.state(|state| state.universe_id).unwrap(),
        workflow_time_ms(ctx),
    )?;
    candidate.push(
        CoreAgentCommand::ReplaceSessionConfig {
            expected_revision,
            config,
        },
        workflow_time_ms(ctx),
    )
}

async fn apply_profile(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    candidate: &mut PreparationCandidate,
    profile: crate::SessionProfileIntent,
    expected_revision: Option<u64>,
) -> Result<ProfileApplySummary, AgentApiError> {
    let config = profile
        .config
        .clone()
        .or_else(|| drive.state().lifecycle.config.clone())
        .unwrap();
    let mut summary = ProfileApplySummary::default();
    let original = SessionToolsetSource::from_state(drive.state()).unwrap();
    let mut source = original.clone();
    source.config = config.clone();
    let environment = profile.environment_to_prepare(candidate.state());
    let request = crate::SessionProfilePreparationRequest {
        session_id: drive.session_id().clone(),
        instructions: profile.instructions,
        environment,
        source: source.clone(),
    };
    let activity_ctx = ctx.clone();
    let activity = activity_ctx.execute_activity(
        WorkflowActivities::prepare_session_profile,
        request,
        activity_options(),
    );
    let prepared = await_activity(ctx, drive, activity)
        .await?
        .map_err(|e| AgentApiError::internal(format!("profile preparation failed: {e}")))??;
    if prepared.toolset.source != source || !original.matches(drive.state()) {
        return Err(AgentApiError::conflict(
            "session changed during profile preparation",
        ));
    }
    candidate.tools(
        prepared.toolset,
        ctx.state(|state| state.universe_id).unwrap(),
        workflow_time_ms(ctx),
    )?;
    if profile.config.is_some() {
        candidate.push(
            CoreAgentCommand::ReplaceSessionConfig {
                expected_revision,
                config,
            },
            workflow_time_ms(ctx),
        )?;
        summary.config_changed = config_changed(drive, candidate);
    }
    // The default fills an empty pointer and never overrides a live
    // selection. The configuration replacement above has already cleared a
    // selection the new document no longer attaches, so the candidate state
    // is the one to consult.
    if let Some(environment_id) = prepared.environment_id
        && candidate
            .state()
            .environment
            .active_environment_id
            .is_none()
    {
        candidate.push(
            CoreAgentCommand::SetActiveEnvironment { environment_id },
            workflow_time_ms(ctx),
        )?;
    }
    summary.active_environment_changed = drive.state().environment.active_environment_id
        != candidate.state().environment.active_environment_id;
    let mut desired = admissions::active_instruction_inputs(candidate.state());
    desired.retain(|key, _| {
        key.as_str() != "instructions.050.profile"
            && !key.as_str().starts_with("instructions.050.profile.")
    });
    desired.extend(prepared.instructions);
    desired.remove(&ContextEntryKey::new("instructions.000.default"));
    if desired.is_empty() {
        let activity_ctx = ctx.clone();
        let activity = activity_ctx.execute_activity(
            WorkflowActivities::put_blob,
            PutBlobRequest {
                bytes: default_instructions().as_bytes().to_vec(),
            },
            activity_options(),
        );
        let reference = await_activity(ctx, drive, activity)
            .await?
            .map_err(|e| AgentApiError::internal(e.to_string()))?;
        desired.insert(
            ContextEntryKey::new("instructions.000.default"),
            ContextEntryInput {
                kind: ContextEntryKind::Instructions,
                content: harness::ContentRef::text(reference),
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            },
        );
    }
    summary.instructions_changed =
        desired != admissions::active_instruction_inputs(candidate.state());
    if summary.instructions_changed {
        candidate.push(
            CoreAgentCommand::ReplaceContextPrefix {
                expected_revision: Some(candidate.state().context.revision),
                key_prefix: ContextEntryKey::new("instructions"),
                entries: desired,
            },
            workflow_time_ms(ctx),
        )?;
    }
    Ok(summary)
}

pub(super) async fn prepare_initial_session(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    args: &AgentSessionArgs,
) -> anyhow::Result<()> {
    if ctx.state(|state| state.ready || !state.setup_requested) {
        return Ok(());
    }
    ctx.state_mut(|state| {
        state.setup_requested = false;
        state.setup_error = None;
    });
    let mut drive = drive_from_state(ctx)?;
    let operation = match &args.setup {
        Some(profile) => SessionOperation::ApplyProfile {
            profile: profile.clone(),
            expected_config_revision: None,
            expected_tools_revision: None,
        },
        None => SessionOperation::Configure {
            config: drive.state().lifecycle.config.clone().unwrap(),
            expected_revision: None,
        },
    };
    let result = execute_operation(ctx, &mut drive, operation)
        .await?
        .map(|_| ());
    ctx.state_mut(|state| match result {
        Ok(()) => {
            state.ready = true;
            state.setup_error = None;
        }
        Err(error) => state.setup_error = Some(error),
    });
    Ok(())
}

/// The observation intent is workflow state; its activity future stays in the
/// concurrent preparation loop so the workflow's public handle remains Send.
#[derive(Clone)]
pub(super) struct PendingRunPreparation {
    pub(super) admission: AgentAdmission,
    source: SessionToolsetSource,
}

pub(super) fn begin_run_preparation(
    ctx: &WorkflowContext<AgentSessionWorkflow>,
    drive: &CoreAgentDrive,
    admission: AgentAdmission,
) {
    let source = SessionToolsetSource::from_state(drive.state()).expect("open session config");
    ctx.state_mut(|state| {
        debug_assert!(state.run_preparation.is_none());
        state.run_preparation = Some(PendingRunPreparation { admission, source });
    });
}

/// The model a run generates with: its override, else the session's. Preparation
/// resolves what is known about it, whether or not the session declares a limit.
fn run_model(
    config: &harness::SessionConfig,
    command: &CoreAgentCommand,
) -> Option<harness::ModelSelection> {
    let CoreAgentCommand::RequestRun(request) = command else {
        return None;
    };
    Some(
        request
            .run_config
            .model_override
            .clone()
            .unwrap_or_else(|| config.model.clone()),
    )
}

/// Every new run passes through preparation, whoever asked for it, so this is where
/// each one picks up the facts resolved for its model.
pub(super) fn take_model_facts(
    command: &mut CoreAgentCommand,
    prepared: &SessionToolsetPreparation,
) {
    if let CoreAgentCommand::RequestRun(request) = command {
        request.model_facts = prepared.model_facts.clone();
    }
}

/// Poll policy reads alongside the session driver, including while its model
/// or tool activity is in flight. Only the driver publishes the observation.
pub(super) async fn run_preparation_loop(ctx: WorkflowContext<AgentSessionWorkflow>) {
    loop {
        ctx.wait_for_state(|state| state.run_preparation.is_some())
            .await;
        let pending = ctx.state(|state| state.run_preparation.clone()).unwrap();
        let run_model = run_model(&pending.source.config, &pending.admission.command);
        let activity = ctx.execute_activity(
            WorkflowActivities::prepare_session_toolset,
            crate::SessionToolsetRequest {
                source: pending.source,
                validate_configuration: false,
                run_model,
            },
            activity_options(),
        );
        let abandoned = ctx.wait_for_state(|state| state.run_preparation.is_none());
        pin_mut!(activity, abandoned);
        let result = futures::select_biased! {
            result = activity => result.map_err(|error| AgentApiError::internal(format!("tool preparation failed: {error}"))).and_then(|result| result),
            _ = abandoned => {
                activity.as_ref().get_ref().cancel();
                let _ = activity.await;
                continue;
            }
        };
        ctx.state_mut(|state| {
            if let Some(pending) = state.run_preparation.take() {
                state.pending_admissions.insert(
                    0,
                    SessionAdmission::PreparedRun {
                        admission: Box::new(pending.admission),
                        result: result.map(Box::new),
                    },
                );
            }
        });
    }
}

pub(super) fn admission_can_pass_preparation(admission: &SessionAdmission) -> bool {
    control_admission(admission)
}

pub(super) fn abandon_pending_run(state: &mut AgentSessionWorkflow) {
    if let Some(pending) = state.run_preparation.take() {
        state.record_admission_failure(failure(
            &pending.admission.command,
            pending.admission.correlation_token,
            AgentApiError::rejected("session closed during tool preparation"),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_rejection_of_an_operation_answers_its_caller_and_leaves_the_session_alive() {
        let summary = ProfileApplySummary::default();
        let rejected = operation_commit_outcome::<()>(
            Err(anyhow::Error::new(errors::StoreDataRejection {
                message: "the reason".to_owned(),
            })),
            summary.clone(),
        )
        .expect("not fatal")
        .expect_err("the caller hears it");
        assert_eq!(rejected.kind, api::AgentApiErrorKind::Internal);
        assert_eq!(rejected.message, "the reason");

        operation_commit_outcome::<()>(Err(anyhow::anyhow!("outage")), summary.clone())
            .expect_err("no receipt for what may have committed");
        assert_eq!(
            operation_commit_outcome(Ok(()), summary.clone()).unwrap(),
            Ok(summary)
        );
    }

    /// A live session opened with the default configuration, or with `compaction`
    /// written in as sessions opened before an omitted policy stayed unset hold it.
    fn opened_live(compaction: Option<harness::CompactionPolicy>) -> CoreAgentDrive {
        let empty =
            CoreAgentDrive::from_replayed(SessionId::new("config-changed"), CoreAgentState::new());
        let mut config = crate::default_session_config(harness::ModelSelection {
            api_kind: harness::ProviderApiKind::OpenAiResponses,
            provider_id: "openai".into(),
            model: "gpt-test".into(),
        });
        config.context.compaction = compaction;
        let mut opening = PreparationCandidate::new(&empty);
        opening
            .push(CoreAgentCommand::OpenSession { config }, 1)
            .unwrap();
        let state = opening.state().clone();
        CoreAgentDrive::from_replayed(empty.session_id().clone(), state)
    }

    fn replaced(live: &CoreAgentDrive, config: harness::SessionConfig) -> PreparationCandidate {
        let mut candidate = PreparationCandidate::new(live);
        candidate
            .push(
                CoreAgentCommand::ReplaceSessionConfig {
                    expected_revision: None,
                    config,
                },
                2,
            )
            .unwrap();
        candidate
    }

    #[test]
    fn config_change_compares_the_admitted_configuration() {
        let live = opened_live(None);
        let current = live.state().lifecycle.config.clone().unwrap();
        assert_eq!(
            current.context.compaction, None,
            "an omitted policy stays unset"
        );
        assert!(!config_changed(&live, &replaced(&live, current.clone())));

        let mut other = current.clone();
        other.model.model = "gpt-other".into();
        assert!(config_changed(&live, &replaced(&live, other)));

        // A session that holds the standalone policy written in for an omitted one
        // keeps it when a profile document still omits it: no change.
        let written = harness::CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens: None,
            target_tokens: None,
        };
        let live = opened_live(Some(written.clone()));
        let candidate = replaced(&live, current);
        assert!(!config_changed(&live, &candidate));
        assert_eq!(
            candidate
                .state()
                .lifecycle
                .config
                .as_ref()
                .unwrap()
                .context
                .compaction,
            Some(written)
        );
    }

    fn pending() -> PendingRunPreparation {
        let config = crate::default_session_config(harness::ModelSelection {
            api_kind: harness::ProviderApiKind::OpenAiResponses,
            provider_id: "openai".into(),
            model: "gpt-test".into(),
        });
        let mut state = CoreAgentState::new();
        state.lifecycle.config = Some(config);
        PendingRunPreparation {
            admission: AgentAdmission {
                command: CoreAgentCommand::RequestRun(harness::RunRequestCommand {
                    requested_by: None,
                    submission_id: Some(SubmissionId::new("prepared")),
                    source: harness::RunRequestSource::Input { input: Vec::new() },
                    run_config: crate::default_run_config(),
                    model_facts: Default::default(),
                    notify_on_terminal: Vec::new(),
                }),
                correlation_token: Some("receipt".into()),
            },
            source: SessionToolsetSource::from_state(&state).unwrap(),
        }
    }

    #[test]
    fn run_model_is_always_the_runs_model() {
        let pending = pending();
        let session_model = pending.source.config.model.clone();
        let other = harness::ModelSelection {
            model: "gpt-other".into(),
            ..session_model.clone()
        };
        let mut command = pending.admission.command.clone();
        let mut config = pending.source.config.clone();
        assert_eq!(run_model(&config, &command), Some(session_model.clone()));

        // A declared limit no longer hides the model: its other facts still apply.
        config.context.input_limit_tokens = Some(100_000);
        assert_eq!(run_model(&config, &command), Some(session_model));

        let CoreAgentCommand::RequestRun(request) = &mut command else {
            unreachable!()
        };
        request.run_config.model_override = Some(other.clone());
        assert_eq!(run_model(&config, &command), Some(other));

        assert_eq!(run_model(&config, &CoreAgentCommand::CompactContext), None);
    }

    /// The same step serves every source of a run. A detached promise's follow-up is
    /// built in the workflow and gets its facts here, as a client's run does.
    #[test]
    fn take_model_facts_sets_every_fact() {
        let pending = pending();
        let facts = harness::RunModelFacts {
            input_limit_tokens: Some(200_000),
            input_types: Some(
                [
                    harness::ModelInputType::Text,
                    harness::ModelInputType::Image,
                ]
                .into_iter()
                .collect(),
            ),
            model_defaults: harness::ModelSettingDefaults {
                reasoning_effort: Some("low".into()),
                max_output_tokens: Some(8_192),
                compaction: Some(harness::CompactionPolicy::Disabled),
            },
        };
        let prepared = SessionToolsetPreparation {
            source: pending.source,
            declarations: Vec::new(),
            tools: Default::default(),
            model_facts: facts.clone(),
            mcp_catalog: None,
        };
        let mut command = pending.admission.command;
        take_model_facts(&mut command, &prepared);
        let CoreAgentCommand::RequestRun(request) = &command else {
            unreachable!()
        };
        assert_eq!(request.model_facts, facts);
        assert_eq!(request.run_config, crate::default_run_config());
    }

    /// An activity an older workflow task scheduled names the model by its old field,
    /// and a preparation held in workflow state carries only a limit.
    #[test]
    fn an_old_toolset_request_decodes_its_capacity_model() {
        let pending = pending();
        let model = pending.source.config.model.clone();
        let mut request = serde_json::to_value(crate::SessionToolsetRequest {
            source: pending.source.clone(),
            validate_configuration: false,
            run_model: Some(model.clone()),
        })
        .unwrap();
        let object = request.as_object_mut().unwrap();
        let value = object.remove("run_model").unwrap();
        object.insert("input_capacity_model".into(), value);
        let decoded: crate::SessionToolsetRequest = serde_json::from_value(request).unwrap();
        assert_eq!(decoded.run_model, Some(model));

        let mut prepared = serde_json::to_value(SessionToolsetPreparation {
            source: pending.source,
            declarations: Vec::new(),
            tools: Default::default(),
            model_facts: Default::default(),
            mcp_catalog: None,
        })
        .unwrap();
        prepared
            .as_object_mut()
            .unwrap()
            .insert("input_limit_tokens".into(), 200_000.into());
        let decoded: SessionToolsetPreparation = serde_json::from_value(prepared).unwrap();
        assert_eq!(
            decoded.model_facts,
            harness::RunModelFacts {
                input_limit_tokens: Some(200_000),
                ..Default::default()
            }
        );
    }

    #[test]
    fn slow_preparation_keeps_controls_admissible_and_blocks_later_mutations() {
        let pending = pending();
        let mut state = AgentSessionWorkflow {
            ready: true,
            setup_requested: false,
            ..Default::default()
        };
        state.core_state.lifecycle.config = Some(pending.source.config.clone());
        state.run_preparation = Some(pending);
        state.queue_admission(AgentAdmission {
            command: CoreAgentCommand::ReplaceSessionConfig {
                config: crate::default_session_config(harness::ModelSelection {
                    api_kind: harness::ProviderApiKind::OpenAiResponses,
                    provider_id: "openai".into(),
                    model: "gpt-test".into(),
                }),
                expected_revision: None,
            },
            correlation_token: None,
        });
        assert!(!admissions::has_admissible_admissions(&state));
        assert!(!wait_loop::workflow_state_has_immediate_work(&state));
        assert!(!wait_loop::workflow_state_allows_continue_as_new(&state));
        assert_eq!(state.status_snapshot().pending_admissions, 2);
        assert!(
            state
                .status_snapshot()
                .pending_submission_ids
                .contains(&SubmissionId::new("prepared")),
            "a run under preparation has not been admitted yet"
        );
        state.queue_admission(AgentAdmission {
            command: CoreAgentCommand::CancelRun {
                requested_by: None,
                run_id: harness::RunId::new(1),
            },
            correlation_token: None,
        });
        assert!(admissions::has_admissible_admissions(&state));
        assert!(wait_loop::workflow_state_has_immediate_work(&state));
    }

    #[test]
    fn closing_pending_preparation_reports_its_receipt_without_poisoning_session() {
        let mut state = AgentSessionWorkflow {
            run_preparation: Some(pending()),
            ..Default::default()
        };
        abandon_pending_run(&mut state);
        assert!(state.run_preparation.is_none());
        assert_eq!(state.admission_failures.len(), 1);
        let failure = &state.admission_failures[0];
        assert_eq!(failure.submission_id, Some(SubmissionId::new("prepared")));
        assert_eq!(failure.correlation_token.as_deref(), Some("receipt"));
        assert!(failure.preparation_error.is_some());
        assert!(state.fatal_error.is_none());
        abandon_pending_run(&mut state);
        assert_eq!(state.admission_failures.len(), 1);
    }

    #[test]
    fn unfinished_setup_cannot_drive_or_continue_as_new() {
        let mut state = AgentSessionWorkflow {
            setup_requested: false,
            ..Default::default()
        };
        state.core_state.context.compaction.phase =
            harness::ContextCompactionPhase::Pending(harness::ContextCompactionPlan {
                run_id: None,
                covered_entry_ids: vec![harness::ContextEntryId::new(1)],
                trigger: harness::ContextCompactionTrigger::Manual,
                estimated_tokens: None,
            });
        assert!(!wait_loop::workflow_state_needs_core_drive_for_state(
            &state
        ));
        assert!(!wait_loop::workflow_state_allows_continue_as_new(&state));
        state.ready = true;
        assert!(wait_loop::workflow_state_needs_core_drive_for_state(&state));
    }

    #[test]
    fn observation_rejects_changed_configuration_and_system_ownership() {
        let pending = pending();
        let mut state = CoreAgentState::new();
        state.lifecycle.config = Some(pending.source.config.clone());
        assert!(pending.source.matches(&state));
        state.lifecycle.config_revision += 1;
        assert!(!pending.source.matches(&state));
        state.lifecycle.config_revision -= 1;
        state
            .workflow_tools
            .system_binding_ids
            .insert(harness::WorkflowToolId::new("foreign"));
        assert!(!pending.source.matches(&state));
    }
}
