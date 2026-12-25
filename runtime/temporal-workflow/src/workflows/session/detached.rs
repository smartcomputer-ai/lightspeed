//! Prepare an already accepted run. Its source holds the settlement snapshot
//! even after the session has pruned the corresponding promise.
use super::*;
use harness::RunId;
use preparation_candidate::PreparationCandidate;
use temporalio_sdk::{ActivityExecutionError, CancellableFuture};

pub(super) fn pending_input(state: &CoreAgentState) -> Option<(RunId, AwaitPromiseResult)> {
    let run = state
        .runs
        .active
        .as_ref()
        .filter(|run| run.needs_preparation())?;
    let harness::RunSource::DetachedPromise {
        promise_id,
        status,
        payload_ref,
        error_ref,
    } = &run.source
    else {
        return None;
    };
    Some((
        run.run_id,
        AwaitPromiseResult {
            promise_id: promise_id.to_string(),
            status: awaits::promise_status_name(*status).to_owned(),
            payload_ref: payload_ref.clone(),
            error_ref: error_ref.clone(),
        },
    ))
}

/// Only errors preparing the input are run failures. A lost append response
/// (including while draining controls) must still propagate to the workflow.
#[derive(Debug)]
pub(super) struct PreparationFailure(pub(super) String);

impl std::fmt::Display for PreparationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for PreparationFailure {}

fn refused(error: impl std::fmt::Display) -> PreparationFailure {
    PreparationFailure(format!("could not prepare detached result: {error}"))
}

async fn observe<T>(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    run_id: RunId,
    activity: impl CancellableFuture<Output = Result<T, ActivityExecutionError>>,
) -> anyhow::Result<Option<T>> {
    match control::race_activity_with_admissions(ctx, drive, activity, |state| {
        state
            .runs
            .active
            .as_ref()
            .is_some_and(|run| run.run_id == run_id && run.needs_preparation())
    })
    .await?
    {
        control::Raced::Preempted => Ok(None),
        control::Raced::Completed(result) => result
            .map(Some)
            .map_err(|error| refused(errors::activity_failure_message(&error)).into()),
    }
}

pub(super) async fn prepare(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    run_id: RunId,
    result: AwaitPromiseResult,
) -> anyhow::Result<()> {
    let activities = ctx.clone();
    let label = format!("Detached promise {} {}", result.promise_id, result.status);
    let materialize = activities.execute_activity(
        WorkflowActivities::materialize_await_result,
        AwaitMaterializationRequest {
            outcome: AwaitOutcome::Terminal,
            results: vec![result],
        },
        preparation::activity_options(),
    );
    let Some(materialized) = observe(ctx, drive, run_id, materialize).await? else {
        return Ok(());
    };
    let summary = activities.execute_activity(
        WorkflowActivities::put_blob,
        PutBlobRequest {
            bytes: format!("{label}. Its result is attached as the next user message.")
                .into_bytes(),
        },
        preparation::activity_options(),
    );
    let Some(summary_ref) = observe(ctx, drive, run_id, summary).await? else {
        return Ok(());
    };
    let source = crate::SessionToolsetSource::from_state(drive.state())
        .ok_or_else(|| refused("missing session configuration"))?;
    let run = drive
        .state()
        .runs
        .active
        .as_ref()
        .expect("active during preparation");
    let run_model = preparation::selected_model(&source.config, &run.run_config);
    let tools = activities.execute_activity(
        WorkflowActivities::prepare_session_toolset,
        crate::SessionToolsetRequest {
            source,
            validate_configuration: false,
            run_model: Some(run_model),
        },
        preparation::activity_options(),
    );
    let Some(prepared) = observe(ctx, drive, run_id, tools).await? else {
        return Ok(());
    };
    let prepared = prepared.map_err(refused)?;
    let universe = ctx
        .state(|state| state.universe_id)
        .expect("initialized session");
    let request = prepare_append(
        drive,
        universe,
        workflow_time_ms(ctx),
        run_id,
        input(label, summary_ref, materialized),
        prepared,
    )
    .map_err(refused)?;
    drive::append_events(ctx, drive, request.expected_head, request.events).await?;
    Ok(())
}

// Publish the observed tools and validated input together. A refusal leaves
// the active run untouched so the ordinary FailRun path can finish it.
pub(super) fn prepare_append(
    drive: &CoreAgentDrive,
    universe: uuid::Uuid,
    now: u64,
    run_id: RunId,
    input: Vec<ContextEntryInput>,
    prepared: crate::SessionToolsetPreparation,
) -> Result<AppendEventsRequest, api::AgentApiError> {
    if !preparation::preparation_matches(&prepared, drive.state(), universe) {
        return Err(api::AgentApiError::conflict(
            "configuration changed during tool preparation",
        ));
    }
    let mut candidate = PreparationCandidate::new(drive);
    let command = CoreAgentCommand::PrepareDetachedRun {
        run_id,
        input,
        model_facts: prepared.model_facts.clone(),
    };
    candidate.tools(prepared, universe, now)?;
    candidate.push(command, now)?;
    if candidate
        .state()
        .runs
        .active
        .as_ref()
        .is_some_and(|run| run.needs_preparation())
    {
        return Err(api::AgentApiError::internal(
            "detached run still needs preparation",
        ));
    }
    candidate.finish(drive)
}

pub(super) fn input(
    label: String,
    summary_ref: BlobRef,
    materialized: AwaitMaterializationResult,
) -> Vec<ContextEntryInput> {
    let mut input = vec![
        workflow_user_message_input(summary_ref, Some(label.clone())),
        workflow_user_message_input(materialized.result_ref, Some(format!("{label} content"))),
    ];
    input.extend(materialized.additional_context);
    input
}

fn workflow_user_message_input(content_ref: BlobRef, preview: Option<String>) -> ContextEntryInput {
    ContextEntryInput {
        kind: ContextEntryKind::Message {
            role: ContextMessageRole::User,
        },
        content: harness::ContentRef {
            content_ref,
            media_type: None,
            provider_kind: None,
        },
        preview,
        origin: None,
        provenance_ref: None,
        token_estimate: None,
    }
}
