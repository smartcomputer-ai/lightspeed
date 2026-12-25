use super::*;

/// A run can be retried after its terminal record has left the reducer. A
/// steering batch disappears even sooner, when its run ends. Only a miss
/// outside these windows needs an activity.
pub(super) async fn check(
    ctx: &WorkflowContext<AgentSessionWorkflow>,
    drive: &CoreAgentDrive,
    command: &CoreAgentCommand,
    correlation_token: Option<&str>,
    before_preparation: bool,
) -> anyhow::Result<Option<CommandAdmissionResult>> {
    let state = drive.state();
    let Some(ref id) = drive::command_submission_id(command) else {
        return Ok(None);
    };
    let is_run = matches!(command, CoreAgentCommand::RequestRun(_));
    let steering = state
        .runs
        .active
        .as_ref()
        .and_then(|run| run.steering_for_submission(id));
    // Same-kind in-memory matches are checked by the harness. A steering
    // command can pass a pending preparation, so check that collision again
    // when the prepared run comes back.
    let cross_kind = if is_run {
        steering.is_some()
    } else {
        preparation::known_run_id(state, id)
    };
    if cross_kind {
        return Ok(Some(conflict(id, correlation_token)));
    }
    if !before_preparation && is_run
        || steering.is_some()
        || !crate::native_history_needed(state)
        || !ctx.patched("native-submission-receipts-v1")
    {
        return Ok(None);
    }
    let Some(receipt) = lookup(ctx, drive, id).await? else {
        return Ok(None);
    };
    let identical = match command {
        CoreAgentCommand::RequestRun(request) => receipt.matches_run(request).is_some(),
        CoreAgentCommand::RequestRunSteering { run_id, input, .. } => {
            receipt.matches_steering(*run_id, input)
        }
        // The reserved key identifies the original queued input even after
        // its run is pruned. Never accept a retry against another target.
        CoreAgentCommand::SteerFromQueue { run_id, .. } => matches!(
            receipt, crate::NativeSubmissionReceipt::Steering { run_id: target, .. } if target == *run_id
        ),
        _ => unreachable!(),
    };
    Ok(Some(if identical {
        CommandAdmissionResult::Accepted
    } else {
        conflict(id, correlation_token)
    }))
}

pub(super) async fn lookup(
    ctx: &WorkflowContext<AgentSessionWorkflow>,
    drive: &CoreAgentDrive,
    id: &SubmissionId,
) -> anyhow::Result<Option<crate::NativeSubmissionReceipt>> {
    ctx.execute_activity(
        WorkflowActivities::native_submission,
        crate::NativeSubmissionRequest {
            session_id: drive.session_id().clone(),
            submission_id: id.clone(),
        },
        activity_options(),
    )
    .await
    .map_err(|error| anyhow::anyhow!(activity_failure_message(&error)))
}

pub(super) fn conflict(
    id: &SubmissionId,
    correlation_token: Option<&str>,
) -> CommandAdmissionResult {
    let rejection = harness::CommandRejection::new(
        harness::CommandRejectionKind::DuplicateSubmission,
        format!("submission id {id} already belongs to a different admission"),
    );
    CommandAdmissionResult::Rejected(AgentAdmissionFailure {
        preparation_error: None,
        submission_id: Some(id.clone()),
        correlation_token: correlation_token.map(str::to_owned),
        kind: AgentAdmissionFailureKind::RejectedCommand,
        message: rejection.to_string(),
        rejection: Some(rejection),
    })
}
