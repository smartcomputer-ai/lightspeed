use super::*;

/// Admit a batch of client admissions against the live drive, appending the
/// resulting events. Used by the outer loop and from inside
/// the drive loop at every action boundary and while an activity is in
/// flight, so cancel/steer/queue land promptly instead of after the run.
pub(super) async fn admit_admissions(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    admissions: Vec<SessionAdmission>,
) -> anyhow::Result<()> {
    for admission in admissions {
        let AgentAdmission {
            mut command,
            correlation_token,
        } = match admission {
            SessionAdmission::Operation(request) => {
                preparation::process_operation(ctx, drive, request).await?;
                continue;
            }
            SessionAdmission::Core(admission) => *admission,
        };
        if let CoreAgentCommand::RequestRun(request) = &mut command {
            // What the run needs is looked up when it starts, not here.
            request.prepare_at_start = true;
            request.model_facts = Default::default();
            if drive.state().lifecycle.status == CoreAgentStatus::Open
                && !ctx.state(|state| state.ready)
            {
                let error = ctx
                    .state(|state| state.setup_error.clone())
                    .unwrap_or_else(|| {
                        api::AgentApiError::rejected("session setup has not completed")
                    });
                record_admission_failure(
                    ctx,
                    preparation::failure(&command, correlation_token, error),
                );
                continue;
            }
        }
        match admit_and_append_command(ctx, drive, command, correlation_token).await? {
            CommandAdmissionResult::Accepted => {}
            CommandAdmissionResult::Rejected(failure) => record_admission_failure(ctx, failure),
        }
    }
    Ok(())
}

/// Take and admit the pending admissions that may land right now against
/// the live drive. Returns whether anything was admitted (accepted or
/// rejected). Two classes are held back, in order, for a later drain:
///
/// - context/config/tool mutations while compaction is pending. Cancellation and
///   force close pass immediately and can abandon the frozen compaction request;
/// - context/config/tool mutations while a turn's generation is in flight.
///   That turn's request is frozen at its planned revisions and the runtime
///   re-derives it from state, so those revisions must not move until the
///   turn completes. Run control (cancel, steer, queue, promise and
///   workflow-tool facts) carries no such revision and lands immediately. The same
///   holds while a run is being prepared, which replaces what it has looked up.
pub(super) async fn drain_pending_admissions(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
) -> anyhow::Result<bool> {
    let compaction_pending = drive.state().context.compaction.is_pending();
    let revisions_held = holds_revisions(drive.state());
    let admissions = ctx.state_mut(|state| {
        if compaction_pending {
            let (now, later) = std::mem::take(&mut state.pending_admissions)
                .into_iter()
                .partition(admissible_during_compaction);
            state.pending_admissions = later;
            return now;
        }
        if !revisions_held {
            return std::mem::take(&mut state.pending_admissions);
        }
        let (now, later): (Vec<_>, Vec<_>) = std::mem::take(&mut state.pending_admissions)
            .into_iter()
            .partition(|admission| admission.admissible_during_turn());
        state.pending_admissions = later;
        now
    });
    if admissions.is_empty() {
        return Ok(false);
    }
    admit_admissions(ctx, drive, admissions).await?;
    // Admitted, rejected or a no-op operation, the work was consumed even when it
    // appended nothing. Without this an execution that only does such work never
    // earns a rollover and its history grows to the server's limit.
    ctx.state_mut(|state| state.execution_has_rollover_checkpoint = true);
    Ok(true)
}

/// Pending admissions that `drain_pending_admissions` would admit now.
pub(super) fn has_admissible_admissions(state: &AgentSessionWorkflow) -> bool {
    if state.core_state.context.compaction.is_pending() {
        return state
            .pending_admissions
            .iter()
            .any(admissible_during_compaction);
    }
    if !holds_revisions(&state.core_state) {
        return !state.pending_admissions.is_empty();
    }
    state
        .pending_admissions
        .iter()
        .any(|admission| admission.admissible_during_turn())
}

fn holds_revisions(state: &CoreAgentState) -> bool {
    state
        .runs
        .active
        .as_ref()
        .is_some_and(|run| run.active_turn_id.is_some() || run.needs_preparation())
}

fn admissible_during_compaction(admission: &SessionAdmission) -> bool {
    admission.core().is_some_and(|admission| {
        matches!(
            admission.command,
            CoreAgentCommand::CancelRun { .. }
                | CoreAgentCommand::ForceCancelRun { .. }
                | CoreAgentCommand::CloseSession { force: true }
        )
    })
}

/// Commands that do not move the config/context/toolset revisions an
/// in-flight turn was planned against.
pub(super) fn admissible_during_turn(command: &CoreAgentCommand) -> bool {
    matches!(
        command,
        CoreAgentCommand::CompactContext
            | CoreAgentCommand::CancelRun { .. }
            | CoreAgentCommand::ForceCancelRun { .. }
            | CoreAgentCommand::RequestRunSteering { .. }
            | CoreAgentCommand::SteerFromQueue { .. }
            | CoreAgentCommand::RespondInteraction(_)
            | CoreAgentCommand::RequestRun(_)
            | CoreAgentCommand::ResolvePromise { .. }
            | CoreAgentCommand::FailWorkflowToolDelivery { .. }
            | CoreAgentCommand::FailWorkflowToolStart { .. }
            | CoreAgentCommand::UnparkToolBatch(_)
            | CoreAgentCommand::CloseSession { .. }
    )
}
