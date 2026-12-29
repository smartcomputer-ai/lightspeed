//! What a run needs is looked up when it starts: whether the session's profile or configuration
//! has changed, its tools, what is known about its model, and the instructions, skills
//! and catalogs of its context. So a run that has waited in the queue sees what was
//! changed meanwhile. Everything goes into the log with one append, together with
//! `Prepared` and the start of the first turn.
use super::*;
use crate::{
    ConfigChange, RunPreparation, RunPreparationRequest, SessionToolsetSource, StartedRun,
};
use harness::{RunId, SESSION_IDENTITY_CONTEXT_KEY};
use preparation_candidate::PreparationCandidate;
use temporalio_sdk::{ActivityExecutionError, CancellableFuture};

/// Why a run could not be prepared. It fails with this message. A lost append response
/// is no such failure and still has to reach the workflow.
#[derive(Debug)]
pub(super) struct PreparationFailure {
    pub(super) message: String,
    /// The run asks for something it cannot have, as opposed to a lookup that broke.
    pub(super) refused: bool,
}

impl PreparationFailure {
    fn broken(error: impl std::fmt::Display) -> Self {
        Self {
            message: format!("could not prepare the run: {error}"),
            refused: false,
        }
    }
}

impl From<api::AgentApiError> for PreparationFailure {
    fn from(error: api::AgentApiError) -> Self {
        Self {
            refused: error.kind != api::AgentApiErrorKind::Internal,
            ..Self::broken(error.message)
        }
    }
}

impl std::fmt::Display for PreparationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for PreparationFailure {}

/// The active run waits for its preparation.
pub(super) fn is_due(state: &CoreAgentState) -> bool {
    state
        .runs
        .active
        .as_ref()
        .is_some_and(harness::ActiveRun::needs_preparation)
}

/// Prepare the active run. Queued runs, a cancellation and steering are admitted
/// meanwhile, and a run that is no longer active needs nothing.
pub(super) async fn prepare(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
) -> anyhow::Result<()> {
    let run = drive
        .state()
        .runs
        .active
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no run to prepare"))?;
    let run_id = run.run_id;
    let started = StartedRun {
        model_override: run.run_config.model_override.clone(),
        reasoning_effort: run.run_config.reasoning_effort.clone(),
        applied: drive.state().lifecycle.origin.clone(),
    };
    let activities = ctx.clone();
    let mut input = Vec::new();
    if let Some(result) = detached_result(drive.state()) {
        let label = match &result.command {
            Some(command) => format!("Detached command `{command}` ({}) ended", result.promise_id),
            None => format!("Detached promise {} {}", result.promise_id, result.status),
        };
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
        input = detached_input(label, summary_ref, materialized);
    }
    let request = request(drive, Some(started))
        .ok_or_else(|| PreparationFailure::broken("the session has no configuration"))?;
    let lookup = activities.execute_activity(
        WorkflowActivities::prepare_run,
        request,
        preparation::activity_options(),
    );
    let Some(prepared) = observe(ctx, drive, run_id, lookup).await? else {
        return Ok(());
    };
    let prepared = prepared.map_err(PreparationFailure::from)?;
    let universe_id = ctx
        .state(|state| state.universe_id)
        .ok_or_else(|| anyhow::anyhow!("initialized session is missing universe id"))?;
    let batch = publication(
        drive,
        universe_id,
        workflow_time_ms(ctx),
        Some((run_id, input)),
        prepared,
    )
    .map_err(PreparationFailure::from)?;
    let step = CoreAgentAction::AppendEvents {
        expected_head: batch.expected_head,
        events: batch.events,
    };
    drive::commit_with_follow_ups(ctx, drive, step).await
}

/// Await one lookup for the run. `None` once the run has ended or is cancelling.
async fn observe<T>(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    run_id: RunId,
    activity: impl CancellableFuture<Output = Result<T, ActivityExecutionError>>,
) -> anyhow::Result<Option<T>> {
    let still_wanted = |state: &CoreAgentState| {
        is_due(state)
            && state
                .runs
                .active
                .as_ref()
                .is_some_and(|run| run.run_id == run_id)
    };
    match control::race_activity_with_admissions(ctx, drive, activity, still_wanted).await? {
        control::Raced::Preempted => Ok(None),
        control::Raced::Completed(result) => result.map(Some).map_err(|error| {
            PreparationFailure::broken(errors::activity_failure_message(&error)).into()
        }),
    }
}

/// Without a run, it only looks at the tools and the context.
pub(super) fn request(
    drive: &CoreAgentDrive,
    run: Option<StartedRun>,
) -> Option<RunPreparationRequest> {
    let state = drive.state();
    let source = SessionToolsetSource::from_state(state)?;
    let identity = ContextEntryKey::new(SESSION_IDENTITY_CONTEXT_KEY);
    Some(RunPreparationRequest {
        run,
        context: RuntimeProjectionRefreshActivityRequest {
            session_id: drive.session_id().clone(),
            config: source.config.clone(),
            active_instruction_inputs: active_instruction_inputs(state),
            active_catalogs: harness::current_catalog_inputs(state),
        },
        source,
        identity: harness::current_context_entry(state, &identity)
            .filter(|entry| matches!(entry.kind, ContextEntryKind::Catalog { .. }))
            .map(harness::context_entry_input_from_active),
    })
}

/// Everything that was looked up, as one append that ends with the run prepared, if there
/// is one. Nothing of it is kept if the harness refuses any part.
pub(super) fn publication(
    drive: &CoreAgentDrive,
    universe_id: uuid::Uuid,
    now: u64,
    run: Option<(RunId, Vec<ContextEntryInput>)>,
    prepared: RunPreparation,
) -> Result<AppendEventsRequest, api::AgentApiError> {
    if prepared.toolset.source.config_revision != drive.state().lifecycle.config_revision {
        return Err(api::AgentApiError::conflict(
            "the configuration changed during its preparation",
        ));
    }
    let mut candidate = PreparationCandidate::new(drive);
    candidate.tools(prepared.toolset, universe_id, now)?;
    // Before the context, which was looked up for the new configuration.
    match prepared.change {
        None => {}
        Some(ConfigChange::Replaced { config, origin }) => candidate.push(
            CoreAgentCommand::ReplaceSessionConfig {
                expected_revision: None,
                config: *config,
                origin,
            },
            now,
        )?,
        Some(ConfigChange::Refused { origin, message }) => candidate.push(
            CoreAgentCommand::RefuseSessionConfig { origin, message },
            now,
        )?,
    }
    for command in prepared.context {
        // The new configuration may have removed the entry already, such as those of a
        // machine that the session has left.
        if let CoreAgentCommand::RemoveContext { key, .. } = &command
            && harness::current_context_entry(candidate.state(), key).is_none()
        {
            continue;
        }
        candidate.push(command, now)?;
    }
    if let Some((run_id, input)) = run {
        candidate.push(
            CoreAgentCommand::PrepareRun {
                run_id,
                input,
                model_facts: prepared.model_facts,
            },
            now,
        )?;
    }
    candidate.finish(drive)
}

fn active_instruction_inputs(
    state: &CoreAgentState,
) -> BTreeMap<ContextEntryKey, ContextEntryInput> {
    state
        .context
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, ContextEntryKind::Instructions))
        .filter_map(|entry| {
            let key = entry.key.clone()?;
            (key.as_str() == "instructions" || key.as_str().starts_with("instructions.")).then(
                || {
                    (
                        key,
                        ContextEntryInput {
                            kind: entry.kind.clone(),
                            content: entry.content.clone(),
                            preview: entry.preview.clone(),
                            origin: entry.origin.clone(),
                            provenance_ref: entry.provenance_ref.clone(),
                            token_estimate: entry.token_estimate.clone(),
                        },
                    )
                },
            )
        })
        .collect()
}

/// The result that a detached run delivers. The run has a snapshot of it, because the
/// session may have forgotten the promise.
pub(super) fn detached_result(state: &CoreAgentState) -> Option<AwaitPromiseResult> {
    let run = state.runs.active.as_ref()?;
    let harness::RunSource::DetachedPromise {
        promise_id,
        status,
        payload_ref,
        error_ref,
    } = &run.source
    else {
        return None;
    };
    Some(AwaitPromiseResult {
        promise_id: promise_id.to_string(),
        status: awaits::promise_status_name(*status).to_owned(),
        payload_ref: payload_ref.clone(),
        error_ref: error_ref.clone(),
        command: state
            .promises
            .promises
            .get(promise_id)
            .and_then(awaits::command_of),
    })
}

pub(super) fn detached_input(
    label: String,
    summary_ref: BlobRef,
    materialized: AwaitMaterializationResult,
) -> Vec<ContextEntryInput> {
    let mut input = vec![
        workflow_user_message_input(summary_ref, Some(label.clone())),
        workflow_user_message_input(
            materialized.visible_ref.unwrap_or(materialized.result_ref),
            Some(format!("{label} content")),
        ),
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
