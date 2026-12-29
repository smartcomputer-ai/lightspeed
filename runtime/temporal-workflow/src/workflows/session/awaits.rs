use super::*;

/// The parked tool batch, if any, derived from typed core state.
pub(super) struct ParkedBatchView {
    pub run_id: harness::RunId,
    pub batch_id: harness::ToolBatchId,
    pub suspension: harness::ToolBatchSuspension,
}

impl ParkedBatchView {
    pub(super) fn spec(&self) -> &harness::AwaitSpec {
        self.suspension.spec()
    }
}

pub(super) fn parked_tool_batch(core_state: &CoreAgentState) -> Option<ParkedBatchView> {
    let active_run = core_state.runs.active.as_ref()?;
    let parked = active_run.parked_tool_batch.as_ref()?;
    let batch = active_run.tool_batches.get(&parked.batch_id)?;
    Some(ParkedBatchView {
        run_id: batch.run_id,
        batch_id: parked.batch_id,
        suspension: parked.suspension.clone(),
    })
}

fn claimable_batch(state: &AgentSessionWorkflow) -> Option<ParkedBatchView> {
    if code_tools::blocks_parent_unpark(state) {
        return None;
    }
    let parked = parked_tool_batch(&state.core_state)?;
    if state
        .pending_tool_batch_unparks
        .iter()
        .any(|unpark| unpark.batch_id == parked.batch_id)
    {
        return None;
    }
    Some(parked)
}

pub(super) fn has_satisfied_await(state: &AgentSessionWorkflow) -> bool {
    let Some(parked) = claimable_batch(state) else {
        return false;
    };
    let non_timeout_ms = parked
        .spec()
        .deadline_at_ms
        .map_or(u64::MAX, |deadline| deadline.saturating_sub(1));
    harness::await_wake(&state.core_state, non_timeout_ms).is_some()
}

// Capture the wake and its snapshot together before yielding to the materializer.
// An interruption observes the same promise state as a timeout.
pub(super) fn await_snapshot(
    state: &AgentSessionWorkflow,
    now: u64,
) -> Option<(ParkedBatchView, AwaitMaterializationRequest)> {
    let parked = claimable_batch(state)?;
    let outcome = harness::await_wake(&state.core_state, now)?;
    let results = promise_snapshot(parked.spec(), &state.core_state);
    Some((parked, AwaitMaterializationRequest { outcome, results }))
}

pub(super) fn nearest_await_wake_ms(state: &AgentSessionWorkflow) -> Option<u64> {
    if code_tools::blocks_parent_unpark(state) {
        return None;
    }
    parked_tool_batch(&state.core_state).and_then(|parked| parked.spec().deadline_at_ms)
}

/// Unpark a tool batch when its Promise wait is satisfied. Explicit
/// await snapshots model-owned Promises into blobs; Joined unparks directly
/// from runtime-owned Promise state.
pub(super) async fn process_satisfied_await(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
) -> anyhow::Result<()> {
    let now = workflow_time_ms(ctx);
    let Some((parked, request)) = ctx.state(|state| await_snapshot(state, now)) else {
        return Ok(());
    };
    let claim = request.outcome;
    let delivered = delivered_by(&request.results);

    // The runtime prepares what the resolved payloads supply beside the
    // results (a sub-agent's linked images, for example); the harness only
    // records and sequences those entries.
    let has_resolved_payload = request
        .results
        .iter()
        .any(|result| result.status == "resolved" && result.payload_ref.is_some());
    let unpark_output = match &parked.suspension {
        harness::ToolBatchSuspension::AwaitTool { .. } => {
            let materialized = ctx
                .execute_activity(
                    WorkflowActivities::materialize_await_result,
                    request,
                    activity_options(),
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            harness::ToolBatchUnparkOutput::AwaitTool {
                delivered,
                visible_ref: materialized.visible_ref,
                result_ref: materialized.result_ref,
                additional_context: materialized.additional_context,
                attachments: materialized.attachments,
            }
        }
        harness::ToolBatchSuspension::JoinedWorkflowCalls { .. } => {
            let additional_context = if has_resolved_payload {
                ctx.execute_activity(
                    WorkflowActivities::prepare_joined_context,
                    JoinedContextPreparationRequest {
                        results: request.results,
                    },
                    activity_options(),
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?
            } else {
                Vec::new()
            };
            harness::ToolBatchUnparkOutput::JoinedWorkflowCalls { additional_context }
        }
    };
    let command = harness::UnparkToolBatchCommand {
        run_id: parked.run_id,
        batch_id: parked.batch_id,
        claim,
        claim_observed_at_ms: now,
        output: unpark_output,
    };
    ctx.state_mut(|state| {
        state
            .pending_tool_batch_unparks
            .push(PendingToolBatchUnpark {
                batch_id: parked.batch_id,
                command,
            });
    });
    Ok(())
}

/// The promises whose end these results show.
pub(super) fn delivered_by(results: &[AwaitPromiseResult]) -> Vec<harness::PromiseId> {
    results
        .iter()
        .filter(|result| matches!(result.status.as_str(), "resolved" | "failed" | "cancelled"))
        .filter_map(|result| harness::PromiseId::try_new(result.promise_id.clone()).ok())
        .collect()
}

pub(super) fn promise_snapshot(
    spec: &harness::AwaitSpec,
    core_state: &CoreAgentState,
) -> Vec<AwaitPromiseResult> {
    spec.promise_ids
        .iter()
        .map(|promise_id| promise_result(promise_id, core_state))
        .collect()
}

pub(super) fn promise_result(
    promise_id: &harness::PromiseId,
    core_state: &CoreAgentState,
) -> AwaitPromiseResult {
    match core_state.promises.promises.get(promise_id) {
        Some(promise) => AwaitPromiseResult {
            promise_id: promise_id.as_str().to_owned(),
            status: promise_status_name(promise.status).to_owned(),
            payload_ref: promise.payload_ref.clone(),
            error_ref: promise.error_ref.clone(),
            command: command_of(promise),
        },
        None => AwaitPromiseResult {
            promise_id: promise_id.as_str().to_owned(),
            status: "unknown".to_owned(),
            payload_ref: None,
            error_ref: None,
            command: None,
        },
    }
}

pub(super) fn command_of(promise: &harness::Promise) -> Option<String> {
    match &promise.source {
        harness::PromiseSource::Process { command, .. } => Some(command.clone()),
        harness::PromiseSource::Timer { .. } | harness::PromiseSource::Workflow { .. } => None,
    }
}

pub(super) fn promise_status_name(status: harness::PromiseStatus) -> &'static str {
    match status {
        harness::PromiseStatus::Pending => "pending",
        harness::PromiseStatus::Resolved => "resolved",
        harness::PromiseStatus::Failed => "failed",
        harness::PromiseStatus::Cancelled => "cancelled",
    }
}
