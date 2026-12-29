//! What a client asks of an idle session beside runs, and the first preparation of a new
//! one. Only run controls may pass meanwhile.
use super::*;
use crate::workflows::WorkflowContextExt as _;
use crate::{SessionOperation, SessionOperationOutcome, SessionOperationRequest};
use api::AgentApiError;
use temporalio_sdk::CancellableFuture;

#[derive(Clone, Debug)]
pub(super) enum SessionAdmission {
    Core(Box<AgentAdmission>),
    Operation(SessionOperationRequest),
}

impl SessionAdmission {
    pub(super) fn core(&self) -> Option<&AgentAdmission> {
        match self {
            Self::Core(admission) => Some(admission),
            Self::Operation(_) => None,
        }
    }
    pub(super) fn admissible_during_turn(&self) -> bool {
        match self {
            Self::Core(admission) => admissions::admissible_during_turn(&admission.command),
            // A busy session answers a refresh with what it has published.
            Self::Operation(_) => true,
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

pub(super) fn known_run_id(state: &CoreAgentState, id: &SubmissionId) -> bool {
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
        preparation_error: Some(Box::new(error)),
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
        match request.operation {
            SessionOperation::Refresh => refresh(ctx, drive).await?,
            SessionOperation::ConfigureExternal { .. }
            | SessionOperation::DiscoverExternalOptions => Err(AgentApiError::new(
                api::AgentApiErrorKind::SessionCapabilityUnavailable,
                "this is a session of Lightspeed's own agent",
            )),
        }
    };
    ctx.state_mut(|state| {
        state
            .operation_outcomes
            .insert(SessionOperationOutcome { receipt, result });
    });
    Ok(())
}

/// Look up the tools and the context of an idle session. While work is going on, what it
/// has published stays.
async fn refresh(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
) -> anyhow::Result<Result<(), AgentApiError>> {
    if drive.state().lifecycle.status != CoreAgentStatus::Open {
        return Ok(Err(AgentApiError::rejected("session is not open")));
    }
    if drive.state().runs.active.is_some() || !drive.state().runs.queued.is_empty() {
        return Ok(Ok(()));
    }
    if drive.state().context.compaction.is_pending() {
        return Ok(Err(AgentApiError::rejected(
            "session preparation requires no pending compaction",
        )));
    }
    let prepared = match prepare_refresh(ctx, drive).await {
        Ok(prepared) => prepared,
        Err(error) => return Ok(Err(error)),
    };
    let appended = drive::append_events(ctx, drive, prepared.expected_head, prepared.events).await;
    operation_commit_outcome(appended)
}

async fn prepare_refresh(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
) -> Result<AppendEventsRequest, AgentApiError> {
    let request = run_preparation::request(drive, None)
        .ok_or_else(|| AgentApiError::internal("the session has no configuration"))?;
    let activity_ctx = ctx.clone();
    let lookup =
        activity_ctx.execute_activity(WorkflowActivities::prepare_run, request, activity_options());
    let prepared = await_activity(ctx, drive, lookup)
        .await?
        .map_err(|error| AgentApiError::internal(errors::activity_failure_message(&error)))??;
    let universe_id = ctx
        .state(|state| state.universe_id)
        .ok_or_else(|| AgentApiError::internal("session universe is missing"))?;
    run_preparation::publication(drive, universe_id, workflow_time_ms(ctx), None, prepared)
}

/// Storage confirms exact-batch retries after a lost response. A commit failure is
/// not evidence of rejection: propagate it without a receipt. A data rejection is that
/// evidence. Nothing was written, so the caller hears it and the session stays as it was.
fn operation_commit_outcome<T>(
    appended: anyhow::Result<T>,
) -> anyhow::Result<Result<(), AgentApiError>> {
    match appended {
        Ok(_) => Ok(Ok(())),
        Err(error) if error.is::<errors::StoreDataRejection>() => {
            Ok(Err(AgentApiError::internal(error.to_string())))
        }
        Err(error) => Err(error),
    }
}

/// Look up the tools and the context of a new session, so that it can be read before its
/// first run, and whoever starts it hears at once what is wrong with its configuration.
pub(super) async fn prepare_initial_session(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
) -> anyhow::Result<()> {
    if ctx.state(|state| state.ready || !state.setup_requested) {
        return Ok(());
    }
    ctx.state_mut(|state| {
        state.setup_requested = false;
        state.setup_error = None;
    });
    let mut drive = drive_from_state(ctx)?;
    let result = refresh(ctx, &mut drive).await?;
    ctx.state_mut(|state| match result {
        Ok(()) => {
            state.ready = true;
            state.setup_error = None;
        }
        Err(error) => state.setup_error = Some(error),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_rejection_of_an_operation_answers_its_caller_and_leaves_the_session_alive() {
        let rejected =
            operation_commit_outcome::<()>(Err(anyhow::Error::new(errors::StoreDataRejection {
                message: "the reason".to_owned(),
            })))
            .expect("not fatal")
            .expect_err("the caller hears it");
        assert_eq!(rejected.kind, api::AgentApiErrorKind::Internal);
        assert_eq!(rejected.message, "the reason");

        operation_commit_outcome::<()>(Err(anyhow::anyhow!("outage")))
            .expect_err("no receipt for what may have committed");
        assert_eq!(operation_commit_outcome(Ok(())).unwrap(), Ok(()));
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
}
