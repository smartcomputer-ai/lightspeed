use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DriveOutcome {
    Idle,
    /// The outer workflow loop has work it will really await right now. The drive
    /// has not reached Idle, so the outer loop comes back to it afterwards.
    YieldForWorkflowWork,
    ContinueAsNew,
}

pub(super) enum CommandAdmissionResult {
    Accepted,
    Rejected(AgentAdmissionFailure),
}

pub(super) async fn append_command(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    command: CoreAgentCommand,
) -> anyhow::Result<()> {
    match admit_and_append_command(ctx, drive, command, None).await? {
        CommandAdmissionResult::Accepted => Ok(()),
        CommandAdmissionResult::Rejected(failure) => {
            anyhow::bail!("workflow setup command rejected: {}", failure.message)
        }
    }
}

pub(super) async fn admit_and_append_command(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    command: CoreAgentCommand,
    correlation_token: Option<String>,
) -> anyhow::Result<CommandAdmissionResult> {
    if let Some(result) =
        receipts::check(ctx, drive, &command, correlation_token.as_deref()).await?
    {
        return Ok(result);
    }
    let interaction = matches!(command, CoreAgentCommand::RespondInteraction(_));
    let submission_id = command_submission_id(&command);
    let reissued = reissued_from_state(&command);
    let action = match drive.admit_command(command, workflow_time_ms(ctx)) {
        Ok(action) => action,
        Err(CoreAgentDriveError::Command(CommandError::Rejected(rejection))) => {
            let message = rejection.to_string();
            return Ok(CommandAdmissionResult::Rejected(AgentAdmissionFailure {
                preparation_error: None,
                submission_id,
                correlation_token,
                kind: AgentAdmissionFailureKind::RejectedCommand,
                message,
                rejection: Some(rejection),
            }));
        }
        // The reducer refused what admission proposed, and nothing was appended.
        // This command is the only thing wrong with the session, so it is the
        // only thing that fails.
        Err(
            CoreAgentDriveError::Domain(error)
            | CoreAgentDriveError::Command(CommandError::Domain(error)),
        ) if !reissued => {
            let rejection = harness::CommandRejection::new(
                harness::CommandRejectionKind::Internal,
                error.to_string(),
            );
            observability::log_admission_refused(ctx, &rejection.message);
            return Ok(CommandAdmissionResult::Rejected(AgentAdmissionFailure {
                preparation_error: None,
                submission_id,
                correlation_token,
                kind: AgentAdmissionFailureKind::RejectedCommand,
                message: rejection.to_string(),
                rejection: Some(rejection),
            }));
        }
        Err(error) => return Err(error.into()),
    };
    // A non-blocking interaction may create a run or steer inline. Only
    // check when the reducer actually proposed delivery. Never commit the
    // response alone if another admission already owns the key.
    if interaction
        && let CoreAgentAction::AppendEvents { events, .. } = &action
        && let Some(key) = events
            .iter()
            .find_map(|event| event.joins.get("submission_id"))
        && ctx.patched("native-submission-receipts-v1")
    {
        let id = SubmissionId::try_new(key.clone())?;
        if receipts::lookup(ctx, drive, &id).await?.is_some() {
            return Ok(receipts::conflict(&id, correlation_token.as_deref()));
        }
    }
    match action {
        CoreAgentAction::AppendEvents {
            expected_head,
            events,
        } => match append_events(ctx, drive, expected_head, events).await {
            Ok(_) => Ok(CommandAdmissionResult::Accepted),
            // The store refused what this command carries, and nothing was written.
            // Whoever sent it can hear about it, and any run going on is not at fault.
            Err(error) if !reissued && error.is::<errors::StoreDataRejection>() => {
                let rejection = harness::CommandRejection::new(
                    harness::CommandRejectionKind::Internal,
                    error.to_string(),
                );
                observability::log_admission_refused(ctx, &rejection.message);
                Ok(CommandAdmissionResult::Rejected(AgentAdmissionFailure {
                    preparation_error: None,
                    submission_id,
                    correlation_token,
                    kind: AgentAdmissionFailureKind::RejectedCommand,
                    message: rejection.to_string(),
                    rejection: Some(rejection),
                }))
            }
            Err(error) => Err(error),
        },
        CoreAgentAction::Idle | CoreAgentAction::Closed => Ok(CommandAdmissionResult::Accepted),
        other => anyhow::bail!("command admission emitted unexpected action: {other:?}"),
    }
}

/// The workflow issues these itself from durable state, with no caller to tell.
/// Failing only the command would repeat a deterministic reducer refusal forever,
/// so the refusal takes the drive's failure path instead. For `FailRun`, which is
/// that path, a refusal ends the workflow.
pub(super) fn reissued_from_state(command: &CoreAgentCommand) -> bool {
    matches!(
        command,
        CoreAgentCommand::UnparkToolBatch(_)
            | CoreAgentCommand::ForceCancelRun { .. }
            | CoreAgentCommand::FailRun { .. }
    )
}

pub(super) fn command_submission_id(command: &CoreAgentCommand) -> Option<SubmissionId> {
    match command {
        CoreAgentCommand::RequestRun(request) => request.submission_id.clone(),
        CoreAgentCommand::RequestRunSteering { submission_id, .. } => Some(submission_id.clone()),
        CoreAgentCommand::SteerFromQueue { queued_run_id, .. } => {
            Some(harness::queued_steering_submission_id(*queued_run_id))
        }
        _ => None,
    }
}

pub(super) async fn process_pending_tool_batch_unparks(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    args: &AgentSessionArgs,
) -> anyhow::Result<DriveOutcome> {
    let unparks = ctx.state_mut(|state| std::mem::take(&mut state.pending_tool_batch_unparks));
    if unparks.is_empty() {
        return Ok(DriveOutcome::Idle);
    }
    let mut drive = drive_from_state(ctx)?;
    for unpark in unparks {
        let command = CoreAgentCommand::UnparkToolBatch(unpark.command);
        match admit_and_append_command(ctx, &mut drive, command, None).await? {
            CommandAdmissionResult::Accepted => {}
            CommandAdmissionResult::Rejected(failure) => {
                // Only a claim that events overtook is rejected, and the satisfied
                // await claims again from the state they left. An unpark that cannot
                // pass on any attempt returns an error above and fails the run.
                record_admission_failure(ctx, failure);
            }
        }
    }
    drive_until_idle(ctx, args, &mut drive).await
}

/// What a run fails with when its preparation fails: nothing here is a defect of the
/// harness unless looking something up broke.
fn failure_kind(error: &anyhow::Error) -> harness::RunFailureKind {
    match error.downcast_ref::<run_preparation::PreparationFailure>() {
        Some(failure) if failure.refused => harness::RunFailureKind::RequestRejected,
        _ => harness::RunFailureKind::Internal,
    }
}

/// A preparation failure or a refused step can fail the current work.
/// A store outage, lost head or unreadable log stays fatal.
pub(super) fn work_refusal_message(error: &anyhow::Error) -> Option<&str> {
    if let Some(error) = error.downcast_ref::<CoreAgentDriveError>() {
        return error.refusal_message();
    }
    if let Some(error) = error.downcast_ref::<run_preparation::PreparationFailure>() {
        return Some(&error.message);
    }
    if let Some(error) = error.downcast_ref::<errors::StoreDataRejection>() {
        return Some(&error.message);
    }
    error
        .downcast_ref::<harness::DomainError>()
        .map(harness::DomainError::message)
}

/// Carry on from what a drive step returned. A refusal fails only the work it was
/// about, then the drive continues, so each pass ends a run or a compaction and the
/// next queued run gets its turn. Nothing else is absorbed.
pub(super) async fn drive_past_refusals(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    args: &AgentSessionArgs,
    mut result: anyhow::Result<DriveOutcome>,
) -> anyhow::Result<DriveOutcome> {
    loop {
        let error = match result {
            Ok(outcome) => return Ok(outcome),
            Err(error) => error,
        };
        let mut drive = fail_refused_work(ctx, error).await?;
        result = drive_until_idle(ctx, args, &mut drive).await;
    }
}

/// Fail the active run with the refusal's text, or the compaction when no run is
/// there to fail. A refused append is simply dropped, and the failure starts from the
/// state as it was. Anything else with nothing to attach to stays fatal, and so does a
/// refusal of this very append.
async fn fail_refused_work(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    error: anyhow::Error,
) -> anyhow::Result<CoreAgentDrive> {
    let Some(message) = work_refusal_message(&error).map(ToOwned::to_owned) else {
        return Err(error);
    };
    let mut drive = drive_from_state(ctx)?;
    let run_id = drive.state().runs.active.as_ref().map(|run| run.run_id);
    if run_id.is_none() && !drive.state().context.compaction.is_pending() {
        return Err(error);
    }
    let kind = failure_kind(&error);
    if kind == harness::RunFailureKind::Internal {
        observability::log_step_refused(ctx, &message);
    }
    let message_ref = activity_calls::put_refusal_blob(ctx, &message).await;
    if let Some(run_id) = run_id {
        let command = CoreAgentCommand::FailRun {
            run_id,
            kind,
            message_ref,
        };
        match admit_and_append_command(ctx, &mut drive, command, None)
            .await
            .map_err(|error| anyhow::anyhow!("failing the refused run: {error}"))?
        {
            CommandAdmissionResult::Accepted => {}
            CommandAdmissionResult::Rejected(failure) => {
                anyhow::bail!("failing the refused run: {}", failure.message)
            }
        }
        record_warning(ctx, format!("run {run_id} failed: {message}"));
    } else {
        let action = drive
            .resume_context_compaction(
                harness::ContextCompactionResult {
                    usage: None,
                    calls: 0,
                    session_id: drive.session_id().clone(),
                    context_revision: drive.state().context.revision,
                    status: harness::ContextCompactionStatus::Failed,
                    failure_ref: Some(message_ref),
                    context_entries: Vec::new(),
                },
                workflow_time_ms(ctx),
            )
            .map_err(|error| anyhow::anyhow!("failing the refused compaction: {error}"))?;
        let CoreAgentAction::AppendEvents {
            expected_head,
            events,
        } = action
        else {
            anyhow::bail!("failing the refused compaction appended nothing: {action:?}");
        };
        append_events(ctx, &mut drive, expected_head, events).await?;
        record_warning(ctx, format!("context compaction failed: {message}"));
    }
    Ok(drive)
}

pub(super) async fn drive_until_idle(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    args: &AgentSessionArgs,
    drive: &mut CoreAgentDrive,
) -> anyhow::Result<DriveOutcome> {
    if let Some(outcome) = history_boundary_outcome(ctx, args) {
        return Ok(outcome);
    }
    loop {
        // Drain controls before planning, including at a restored Started
        // boundary. A cancelled run is never prepared.
        admissions::drain_pending_admissions(ctx, drive).await?;
        if run_preparation::is_due(drive.state()) {
            run_preparation::prepare(ctx, drive).await?;
            if let Some(outcome) = drive_boundary_after_commit(ctx, args) {
                return Ok(outcome);
            }
            continue;
        }
        match drive.next_action_unbounded(workflow_time_ms(ctx))? {
            CoreAgentAction::AppendEvents {
                expected_head,
                events,
            } => {
                if workspace_syncs::before_run_end(ctx, drive, &events).await? {
                    continue;
                }
                let step = CoreAgentAction::AppendEvents {
                    expected_head,
                    events,
                };
                commit_with_follow_ups(ctx, drive, step).await?;
            }
            CoreAgentAction::GenerateLlm { request } => {
                if let control::Raced::Completed(result) =
                    call_llm_generate(ctx, drive, request).await?
                {
                    let resume = drive.resume_generation(result, workflow_time_ms(ctx))?;
                    commit_with_follow_ups(ctx, drive, resume).await?;
                }
            }
            CoreAgentAction::CompactContext { request } => {
                if let control::Raced::Completed(result) =
                    call_context_compact(ctx, drive, request).await?
                {
                    let resume = drive.resume_context_compaction(result, workflow_time_ms(ctx))?;
                    commit_with_follow_ups(ctx, drive, resume).await?;
                }
            }
            CoreAgentAction::InvokeTools { request } => {
                let request = match request.promise_control_argument_request() {
                    Some(argument_request) => {
                        let facts =
                            call_tool_prepare_promise_controls(ctx, argument_request).await?;
                        harness::attach_promise_control_runtime(drive.state(), request, facts)?
                    }
                    None => request,
                };
                tool_batches::invoke_tool_batch(ctx, drive, request).await?;
            }
            CoreAgentAction::Idle | CoreAgentAction::Closed => {
                if !args.auto_reject_approvals || !auto_reject_pending_approvals(ctx, drive).await?
                {
                    maybe_close_on_terminal(ctx, args, drive).await?;
                    return Ok(DriveOutcome::Idle);
                }
            }
            CoreAgentAction::StepLimitReached => {
                anyhow::bail!("unbounded hosted drive unexpectedly reached a step limit");
            }
        }
        if let Some(outcome) = drive_boundary_after_commit(ctx, args) {
            return Ok(outcome);
        }
    }
}

/// Store a step together with everything that follows from it, up to the next model
/// call, tool call or wait. So a call is stored as started before it runs and its
/// result before a model sees it, each with one trip to the store. The step may be the
/// only copy of an activity's result. One that proposes nothing has nothing to keep,
/// and the next plan decides.
pub(super) async fn commit_with_follow_ups(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    step: CoreAgentAction,
) -> anyhow::Result<()> {
    // Also what a compaction or a generation held back: it goes before the next one.
    let waiting = ctx.state(|state| !state.pending_admissions.is_empty());
    let holds_run_end = workspace_syncs::holds_run_end(ctx, drive);
    let step = drive.follow_up(step, workflow_time_ms(ctx), |state, next| {
        // A stop or a steer counts from here on, and a context entry that has lost its
        // source goes before the next request.
        holds_run_end(next) || waiting || next_cleanup_command(state).is_some()
    })?;
    if let CoreAgentAction::AppendEvents {
        expected_head,
        events,
    } = step
    {
        append_events(ctx, drive, expected_head, events).await?;
    }
    Ok(())
}

/// Context entries whose source is gone, one at a time. This uses only recorded source
/// identity and performs no discovery, including when selection changed in a tool
/// result during an active run.
fn next_cleanup_command(state: &CoreAgentState) -> Option<CoreAgentCommand> {
    invalid_environment_prompt_command(state)
        .or_else(|| retired_environment_platform_catalog_command(state))
        .or_else(|| invalid_environment_catalog_command(state))
        .or_else(|| invalid_environment_attachment_catalog_command(state))
        .or_else(|| invalid_vfs_skill_catalog_command(state))
}

/// What the drive does after each arm's commit, before it plans again: roll over if
/// that is due, or hand over to the outer loop so transport work goes out now. A
/// spawned sub-agent starts before the next generation instead of when the
/// run next parks. Only a commit or a pre-empting admission gets here, so a yield
/// always follows real progress.
fn drive_boundary_after_commit(
    ctx: &WorkflowContext<AgentSessionWorkflow>,
    args: &AgentSessionArgs,
) -> Option<DriveOutcome> {
    let now_ms = workflow_time_ms(ctx);
    ctx.state_mut(|state| {
        state.execution_has_rollover_checkpoint = true;
        wait_loop::forget_ended_rollover_blockers(state, now_ms);
    });
    history_boundary_outcome(ctx, args).or_else(|| {
        ctx.state(|state| wait_loop::transport_work_due(state, now_ms))
            .then_some(DriveOutcome::YieldForWorkflowWork)
    })
}

async fn auto_reject_pending_approvals(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
) -> anyhow::Result<bool> {
    const NOTE: &str = "approval required, but no approval surface reaches this session";
    if drive.state().runs.active.is_none() {
        return Ok(false);
    }
    let pending = drive
        .state()
        .runs
        .active
        .as_ref()
        .expect("active run was resolved above")
        .open_interactions()
        .map(|record| record.request.clone())
        .collect::<Vec<_>>();
    if pending.is_empty() {
        return Ok(false);
    }
    for approval in pending {
        let response = match &approval.continuation {
            harness::InteractionContinuation::ProviderMcp {
                provider_request_id,
            } => {
                let (bytes, entry) = crate::provider_mcp_approval_response(
                    provider_request_id,
                    false,
                    "MCP tool call auto-rejected in unattended session",
                );
                ctx.execute_activity(
                    WorkflowActivities::put_blob,
                    PutBlobRequest { bytes },
                    activity_options(),
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
                Some(entry)
            }
            harness::InteractionContinuation::RuntimeMcp { .. }
            | harness::InteractionContinuation::Input => None,
        };
        match admit_and_append_command(
            ctx,
            drive,
            CoreAgentCommand::RespondInteraction(harness::InteractionResponseCommand {
                interaction_id: approval.interaction_id,
                action: harness::InteractionAction::Decline,
                values: Default::default(),
                note: Some(NOTE.to_owned()),
                responded_by: None,
                response,
                delivery: None,
            }),
            None,
        )
        .await?
        {
            CommandAdmissionResult::Accepted => {}
            CommandAdmissionResult::Rejected(failure) => {
                anyhow::bail!("auto-reject approval command failed: {}", failure.message)
            }
        }
    }
    Ok(true)
}

fn history_boundary_outcome(
    ctx: &WorkflowContext<AgentSessionWorkflow>,
    args: &AgentSessionArgs,
) -> Option<DriveOutcome> {
    let now_ms = workflow_time_ms(ctx);
    history_boundary_outcome_for(
        wait_loop::history_rollover_due(ctx, args),
        ctx.all_handlers_finished() && ctx.state(wait_loop::workflow_state_allows_continue_as_new),
        ctx.state(|state| wait_loop::outer_loop_can_clear_now(state, now_ms)),
    )
}

/// A blocked rollover yields only to an outer loop that will really await
/// something. Workflow time is frozen within an activation, so yielding to one that
/// has nothing to await returns straight here and never gives the poll back: the
/// process stops polling every role until it is killed. Every other blocker needs
/// the drive or the clock, so the drive carries on and asks again at its next commit.
pub(super) fn history_boundary_outcome_for(
    rollover_due: bool,
    continuation_safe: bool,
    outer_loop_can_clear: bool,
) -> Option<DriveOutcome> {
    if !rollover_due {
        return None;
    }
    if continuation_safe {
        return Some(DriveOutcome::ContinueAsNew);
    }
    outer_loop_can_clear.then_some(DriveOutcome::YieldForWorkflowWork)
}

async fn maybe_close_on_terminal(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    args: &AgentSessionArgs,
    drive: &mut CoreAgentDrive,
) -> anyhow::Result<()> {
    if !should_close_on_terminal(args, drive.state()) {
        return Ok(());
    }
    match admit_and_append_command(
        ctx,
        drive,
        CoreAgentCommand::CloseSession { force: false },
        None,
    )
    .await?
    {
        CommandAdmissionResult::Accepted => Ok(()),
        CommandAdmissionResult::Rejected(failure) => {
            record_admission_failure(ctx, failure);
            Ok(())
        }
    }
}

pub(super) fn should_close_on_terminal(args: &AgentSessionArgs, state: &CoreAgentState) -> bool {
    args.close_on_terminal
        && state.lifecycle.status == CoreAgentStatus::Open
        && !state.runs.finished.is_empty()
        && state.runs.active.is_none()
        && state.runs.queued.is_empty()
        && !state.context.compaction.is_pending()
        && state.promises.pending_followups().next().is_none()
}

pub(super) async fn append_events(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    expected_head: Option<SessionPosition>,
    events: Vec<harness::storage::UncommittedStoredEvent>,
) -> anyhow::Result<Vec<CoreAgentEntry>> {
    if events.is_empty() {
        return Ok(Vec::new());
    }
    let appended = ctx
        .execute_activity(
            WorkflowActivities::append_events,
            AppendEventsRequest {
                session_id: drive.session_id().clone(),
                expected_head,
                events,
            },
            activity_options(),
        )
        .await
        .map_err(|error| errors::append_failure(&error))?;
    // These events are durable now, so nothing from here is a refusal that a failed
    // run could answer. The errors stay untyped to keep them fatal.
    let entries = drive
        .resume_appended(appended.entries)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    ctx.state_mut(|state| -> anyhow::Result<()> {
        for entry in &entries {
            apply_appended_entry(state, entry)?;
        }
        state.queue_emissions_for_entries(&entries)?;
        state.execution_has_rollover_checkpoint = true;
        Ok(())
    })
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    // Each cleanup looks for the next one itself once it is stored.
    if let Some(command) = next_cleanup_command(drive.state()) {
        Box::pin(append_command(ctx, drive, command)).await?;
    }
    Ok(entries)
}

/// Capture cancellations before a later entry in this append can prune the source.
pub(super) fn apply_appended_entry(
    state: &mut AgentSessionWorkflow,
    entry: &CoreAgentEntry,
) -> anyhow::Result<()> {
    harness::apply_event(&mut state.core_state, entry)
        .map_err(|error| anyhow::anyhow!("apply session entry: {error}"))?;
    state.queue_execution_cancel_for_entry(entry);
    state.queue_promise_cancellation_for_entry(entry);
    Ok(())
}

pub(super) fn drive_from_state(
    ctx: &WorkflowContext<AgentSessionWorkflow>,
) -> anyhow::Result<CoreAgentDrive> {
    let (session_id, core_state) =
        ctx.state(|state| (state.session_id.clone(), state.core_state.clone()));
    let Some(session_id) = session_id else {
        anyhow::bail!("missing initialized agent session id");
    };
    Ok(CoreAgentDrive::from_replayed(session_id, core_state))
}

/// Skills of attached workspaces, once the configuration looks for none.
pub(super) fn invalid_vfs_skill_catalog_command(
    state: &CoreAgentState,
) -> Option<CoreAgentCommand> {
    let config = state.lifecycle.config.as_ref();
    let enabled = config
        .and_then(|config| config.workspaces.as_ref())
        .is_some_and(|workspaces| workspaces.skills);
    remove_entry(state, "runtime.catalog.skills.vfs", |origin| {
        origin == "runtime.vfs.skills" && !enabled
    })
}

const ENVIRONMENT_PROMPT_KEY: &str = "instructions.110.environment";

/// Instructions of a machine that the session has left, or may not read them from.
pub(super) fn invalid_environment_prompt_command(
    state: &CoreAgentState,
) -> Option<CoreAgentCommand> {
    remove_entry(state, ENVIRONMENT_PROMPT_KEY, |origin| {
        is_from_other_machine(state, origin, |environment_use| {
            environment_use.instructions
        })
    })
}

/// Skills of a machine that the session has left, or may not read them from.
pub(super) fn invalid_environment_catalog_command(
    state: &CoreAgentState,
) -> Option<CoreAgentCommand> {
    remove_entry(state, "runtime.catalog.skills.environment", |origin| {
        is_from_other_machine(state, origin, |environment_use| environment_use.skills)
    })
}

/// What the session is told about its machine, once it has none. After a move, the next
/// refresh replaces it and says so.
pub(super) fn invalid_environment_attachment_catalog_command(
    state: &CoreAgentState,
) -> Option<CoreAgentCommand> {
    remove_entry(state, "runtime.catalog.environments", |_| {
        state.environment().is_none()
    })
}

fn is_from_other_machine(
    state: &CoreAgentState,
    origin: &str,
    enabled: impl Fn(&harness::EnvironmentUse) -> bool,
) -> bool {
    origin
        .strip_prefix("runtime.environment:")
        .is_some_and(|source| {
            !state
                .environment()
                .is_some_and(|(environment, environment_use)| {
                    environment.environment_id == source && enabled(environment_use)
                })
        })
}

/// Remove a published entry if `is_gone` says so of its origin. Uses recorded facts only,
/// and looks nothing up.
fn remove_entry(
    state: &CoreAgentState,
    key: &str,
    is_gone: impl Fn(&str) -> bool,
) -> Option<CoreAgentCommand> {
    let key = ContextEntryKey::new(key);
    let entry = harness::current_context_entry(state, &key)?;
    let gone = entry.origin.as_deref().is_some_and(is_gone);
    (state.lifecycle.status == CoreAgentStatus::Open && gone).then_some(
        CoreAgentCommand::RemoveContext {
            expected_revision: None,
            key,
        },
    )
}

pub(super) const RETIRED_ENVIRONMENT_PLATFORM_CATALOG_KEY: &str =
    "runtime.catalog.active_environment";

/// Remove observations persisted by earlier workers. Live details come from environment_read.
pub(super) fn retired_environment_platform_catalog_command(
    state: &CoreAgentState,
) -> Option<CoreAgentCommand> {
    let key = ContextEntryKey::new(RETIRED_ENVIRONMENT_PLATFORM_CATALOG_KEY);
    harness::current_context_entry(state, &key)?;
    (state.lifecycle.status == CoreAgentStatus::Open && !state.context.compaction.is_pending())
        .then_some(CoreAgentCommand::RemoveContext {
            expected_revision: None,
            key,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_refusals_of_the_work_count_as_refusals() {
        let domain = harness::DomainError::InvariantViolation("the reason".to_owned());
        for error in [
            anyhow::Error::from(domain.clone()),
            CoreAgentDriveError::Domain(domain.clone()).into(),
            CoreAgentDriveError::Command(CommandError::Domain(domain.clone())).into(),
            CoreAgentDriveError::Planning(harness::PlanningError::Domain(domain.clone())).into(),
            anyhow::Error::new(errors::StoreDataRejection {
                message: "the reason".to_owned(),
            }),
        ] {
            assert_eq!(work_refusal_message(&error), Some("the reason"));
        }
        let rejected_again = errors::StoreDataRejection {
            message: "the reason".to_owned(),
        };
        for error in [
            anyhow::anyhow!("activity failed: expected head mismatch"),
            // How a rejection of failing the run itself comes back: fatal.
            anyhow::anyhow!("failing the refused run: {rejected_again}"),
            // What the drive leaves behind once events are durable.
            anyhow::anyhow!("{domain}"),
            CoreAgentDriveError::Command(CommandError::Rejected(harness::CommandRejection::new(
                harness::CommandRejectionKind::ActiveWork,
                "busy",
            )))
            .into(),
            CoreAgentDriveError::Codec(harness::CodecError::Unsupported {
                kind: "lightspeed.core.unknown".to_owned(),
                version: 1,
            })
            .into(),
        ] {
            assert_eq!(work_refusal_message(&error), None, "{error}");
        }
    }

    #[test]
    fn a_refusal_of_fail_run_does_not_become_a_rejected_command() {
        assert!(reissued_from_state(&CoreAgentCommand::FailRun {
            run_id: harness::RunId::new(1),
            message_ref: BlobRef::from_bytes(b"the reason"),
            kind: harness::RunFailureKind::Internal,
        }));
    }
}
