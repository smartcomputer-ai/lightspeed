//! Tool batch execution.
//!
//! A batch is every tool call of one model response. Ordinary calls run first,
//! one Temporal activity per call, and resume the drive progressively: each
//! terminal result appends durably on its own, so a slow or failed call never
//! restarts a completed sibling, and losing a worker fails only the calls it was
//! running. The drive then re-dispatches what is still pending. Once only `await`
//! and workflow-tool calls remain they run in one activity, because they suspend
//! the batch on commit and so must commit together. That activity does no slow
//! work: workflow-tool calls only build effects, which start after the commit.

use crate::workflows::WorkflowContextExt as _;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures::FutureExt;
use futures::future::poll_fn;
use harness::{ToolCallStatus, ToolExecutionSpec, ToolId, ToolInvocationResult, ToolParallelism};
use temporalio_sdk::{ActivityExecutionError, CancellableFuture};

use crate::{
    AwaitEnvironmentReadyActivityRequest, AwaitEnvironmentReadyActivityResult,
    MAX_CONCURRENT_TOOL_CALLS_PER_BATCH, ToolInvokeCallActivityRequest,
    ToolInvokeCallActivityResult, boundary_error_blob_activity_options,
    environment_ready_activity_options, tool_call_activity_options,
};

use super::*;

/// Longest boundary-failure message recorded for the model; put_blob inputs
/// stay bounded even for pathological error chains.
const MAX_BOUNDARY_ERROR_BYTES: usize = 16 * 1024;

/// Run one dispatch of a batch and commit its results. The drive plans again from
/// the state that leaves, so nothing here hands a result back to be overwritten.
pub(super) async fn invoke_tool_batch(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    request: ToolInvocationBatchRequest,
) -> anyhow::Result<()> {
    let groups = execution_groups(drive.state(), &request);
    if groups.is_empty() {
        return invoke_tool_batch_as_unit(ctx, drive, request).await;
    }
    for group in groups {
        if !control::tool_batch_still_wanted(drive.state(), request.run_id, request.batch_id) {
            // A cancel or a park landed while an earlier group ran. The rest of
            // the batch stays pending for the next plan to cancel or re-dispatch.
            break;
        }
        execute_call_group(ctx, drive, &request, group).await?;
    }
    Ok(())
}

/// `await` defers the whole batch and admitted workflow-tool calls share
/// batch-scoped emission ordering; both wait for the batch activity.
fn runs_in_batch_activity(call: &harness::ToolInvocationRequest) -> bool {
    call.workflow_tool.is_some()
        || call
            .tool_id
            .as_ref()
            .is_some_and(|id| id.as_str() == harness::AWAIT_TOOL_ID)
}

async fn invoke_tool_batch_as_unit(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    request: ToolInvocationBatchRequest,
) -> anyhow::Result<()> {
    let run_id = request.run_id;
    let batch_id = request.batch_id;
    let activity_ctx = ctx.clone();
    let activity = activity_ctx.execute_activity(
        WorkflowActivities::tool_invoke_batch,
        ToolInvokeBatchActivityRequest {
            request: request.clone(),
        },
        crate::tool_batch_activity_options(),
    );
    let outcome = match control::race_activity_with_admissions(ctx, drive, activity, |state| {
        !control::tool_batch_abandoned(state, run_id, batch_id)
    })
    .await?
    {
        control::Raced::Completed(outcome) => outcome,
        control::Raced::Preempted => return Ok(()),
    };
    let resume = match outcome {
        Ok(outcome) => drive.resume_tool_batch_outcome(outcome, workflow_time_ms(ctx))?,
        Err(error) => {
            let status = boundary_call_status(&error);
            let error_ref = put_boundary_error_blob(ctx, &format!("{error}")).await;
            let results = request
                .calls
                .iter()
                .map(|call| boundary_call_result(call.call_id.clone(), status, error_ref.clone()))
                .collect();
            drive.resume_tool_batch(
                harness::ToolInvocationBatchResult {
                    run_id: request.run_id,
                    turn_id: request.turn_id,
                    batch_id: request.batch_id,
                    results,
                },
                workflow_time_ms(ctx),
            )?
        }
    };
    drive::commit_with_follow_ups(ctx, drive, resume).await
}

/// Execution order over the indices of the per-call calls: consecutive
/// parallel-safe calls run concurrently; an exclusive call runs alone, in original
/// batch order. Each call still sees the whole dispatch as its siblings, so a batch
/// rule holds across calls that wait for the batch activity.
fn execution_groups(
    state: &CoreAgentState,
    request: &ToolInvocationBatchRequest,
) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut last_parallel_safe = false;
    for (index, call) in request.calls.iter().enumerate() {
        if runs_in_batch_activity(call) {
            continue;
        }
        let parallel_safe =
            call_parallelism(state, call.tool_id.as_ref()) == ToolParallelism::ParallelSafe;
        match groups.last_mut() {
            Some(group) if parallel_safe && last_parallel_safe => group.push(index),
            _ => groups.push(vec![index]),
        }
        last_parallel_safe = parallel_safe;
    }
    groups
}

type CallActivityOutcome = Result<ToolInvokeCallActivityResult, ActivityExecutionError>;

/// One in-flight call activity. The future is the SDK's cancellable activity
/// future itself (no wrapper), so a preempting cancel can reach it; it is
/// polled with the caller's context directly — combinators with internal
/// waker machinery (e.g. `FuturesUnordered`) trip the SDK's nondeterminism
/// detector ([TMPRL1100]) and must not be used inside workflow code.
struct InflightCall<'a> {
    index: usize,
    activity: Pin<Box<dyn CancellableFuture<Output = CallActivityOutcome> + 'a>>,
}

/// Resolve the first ready in-flight call, removing it from `inflight`.
async fn first_ready_call(inflight: &mut Vec<InflightCall<'_>>) -> (usize, CallActivityOutcome) {
    poll_fn(|cx: &mut Context<'_>| {
        for position in 0..inflight.len() {
            if let Poll::Ready(outcome) = inflight[position].activity.as_mut().poll(cx) {
                let call = inflight.remove(position);
                return Poll::Ready((call.index, outcome));
            }
        }
        Poll::Pending
    })
    .await
}

/// Cancel every in-flight call (`TryCancel`) and let the futures resolve; their
/// results are discarded, because the batch they belong to is over.
async fn abandon_inflight_calls(
    ctx: &WorkflowContext<AgentSessionWorkflow>,
    request: &ToolInvocationBatchRequest,
    inflight: Vec<InflightCall<'_>>,
) {
    for call in inflight {
        command_watch::give_up_start(ctx, request.started_command(call.index));
        call.activity.as_ref().get_ref().cancel();
        let _ = call.activity.await;
    }
}

/// Run one group of calls and commit their results as they finish. Calls that
/// need an approval report it before any remote I/O and stay pending; the group
/// parks once for all of them when the window drains, so ungated siblings finish
/// first and a run parks once per dispatch however many calls are gated.
async fn execute_call_group(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    request: &ToolInvocationBatchRequest,
    group: Vec<usize>,
) -> anyhow::Result<()> {
    let activity_ctx = ctx.clone();
    let mut pending = group.into_iter();
    let mut inflight: Vec<InflightCall<'_>> = Vec::new();
    let mut gated = Vec::new();
    loop {
        // An admission can land in any wait below, including the readiness wait
        // inside `resume_call`, so this runs before anything new starts.
        if control::tool_batch_abandoned(drive.state(), request.run_id, request.batch_id) {
            abandon_inflight_calls(ctx, request, inflight).await;
            return Ok(());
        }
        // Topped-up window: at most MAX_CONCURRENT_TOOL_CALLS_PER_BATCH
        // activities execute at once, so one model turn cannot fan out
        // unbounded concurrent work.
        while inflight.len() < MAX_CONCURRENT_TOOL_CALLS_PER_BATCH {
            let Some(index) = pending.next() else { break };
            inflight.push(start_call_activity(
                &activity_ctx,
                drive.state(),
                request,
                index,
            ));
        }
        if inflight.is_empty() {
            break;
        }
        // Race the window against client admissions: a steer or a queued run is
        // admitted and execution continues; the check above then abandons every
        // in-flight call if a cancel ended this batch.
        let ready = {
            let wait = ctx.wait_for_state(admissions::has_admissible_admissions);
            let next = first_ready_call(&mut inflight).fuse();
            pin_mut!(wait, next);
            select_biased! {
                ready = next => Some(ready),
                _ = wait => None,
            }
        };
        let resumed = match ready {
            Some((index, Ok(ToolInvokeCallActivityResult::NeedsApproval { subject }))) => {
                gated.push(harness::RuntimeMcpApprovalRequest {
                    call_id: request.calls[index].call_id.clone(),
                    subject,
                });
                Ok(())
            }
            Some((index, outcome)) => resume_call(ctx, drive, request, index, outcome).await,
            None => admissions::drain_pending_admissions(ctx, drive)
                .await
                .map(|_| ()),
        };
        // A refusal here ends the run while the workflow lives on, so the siblings
        // must not keep working for a run that is gone.
        if let Err(error) = resumed {
            abandon_inflight_calls(ctx, request, inflight).await;
            return Err(error);
        }
    }
    if gated.is_empty() {
        return Ok(());
    }
    let park =
        drive.request_runtime_mcp_approvals(request.batch_id, gated, workflow_time_ms(ctx))?;
    drive::commit_with_follow_ups(ctx, drive, park).await
}

fn start_call_activity<'a>(
    activity_ctx: &'a WorkflowContext<AgentSessionWorkflow>,
    state: &CoreAgentState,
    request: &ToolInvocationBatchRequest,
    index: usize,
) -> InflightCall<'a> {
    InflightCall {
        index,
        activity: Box::pin(call_activity(activity_ctx, state, request, index)),
    }
}

fn call_activity<'a>(
    activity_ctx: &'a WorkflowContext<AgentSessionWorkflow>,
    state: &CoreAgentState,
    request: &ToolInvocationBatchRequest,
    index: usize,
) -> impl CancellableFuture<Output = CallActivityOutcome> + use<'a> {
    let execution = call_execution_spec(state, request.calls[index].tool_id.as_ref());
    let call_request = request
        .call_request(index, execution)
        .expect("group indices come from this batch request");
    activity_ctx.execute_activity(
        WorkflowActivities::tool_invoke_call,
        ToolInvokeCallActivityRequest {
            request: call_request,
        },
        tool_call_activity_options(execution),
    )
}

/// Accept one call outcome: an activity failure (deadline, exhausted retries,
/// infrastructure) becomes an ordinary terminal failed call result, a
/// cancelled activity records a terminal cancelled result, and a result whose
/// call id does not match the scheduled call is rejected as a boundary
/// failure. A call that did not execute because its active environment is
/// still provisioning waits for readiness in a dedicated heartbeated activity
/// and is re-dispatched once. The drive then appends the durable
/// per-call completion. The caller keeps approval outcomes for its one park.
async fn resume_call(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    request: &ToolInvocationBatchRequest,
    index: usize,
    outcome: Result<ToolInvokeCallActivityResult, ActivityExecutionError>,
) -> anyhow::Result<()> {
    let outcome = match outcome {
        Ok(ToolInvokeCallActivityResult::EnvironmentNotReady { environment_id }) => {
            match await_environment_then_redispatch(ctx, drive, request, index, environment_id)
                .await?
            {
                Some(outcome) => outcome,
                // Preempted by a cancel: the call stays pending until the next
                // plan records it as cancelled, so there is nothing to resume.
                None => return Ok(()),
            }
        }
        Ok(ToolInvokeCallActivityResult::Completed { result }) => CallOutcome::Completed(result),
        Ok(ToolInvokeCallActivityResult::NeedsApproval { .. }) => {
            unreachable!("execute_call_group keeps approval outcomes for its park")
        }
        Err(error) => CallOutcome::ActivityFailed(Box::new(error)),
    };
    let scheduled_call_id = &request.calls[index].call_id;
    let started = request.started_command(index);
    let starts_command = started.is_some();
    if outcome.leaves_command_unseen(scheduled_call_id) {
        command_watch::give_up_start(ctx, started);
    }
    let result = match outcome {
        CallOutcome::Completed(result) if result.call_id == *scheduled_call_id => result,
        CallOutcome::Completed(result) => {
            let error_ref = put_boundary_error_blob(
                ctx,
                &format!(
                    "tool runtime returned a result for call {} instead of the scheduled call {}",
                    result.call_id, scheduled_call_id
                ),
            )
            .await;
            boundary_call_result(scheduled_call_id.clone(), ToolCallStatus::Failed, error_ref)
        }
        CallOutcome::ActivityFailed(error) => {
            let status = boundary_call_status(&error);
            let execution =
                call_execution_spec(drive.state(), request.calls[index].tool_id.as_ref());
            let message = call_boundary_failure_text(execution, starts_command, &error);
            let error_ref = put_boundary_error_blob(ctx, &message).await;
            boundary_call_result(scheduled_call_id.clone(), status, error_ref)
        }
        CallOutcome::EnvironmentUnusable(message) => {
            let error_ref = put_boundary_error_blob(ctx, &message).await;
            boundary_call_result(scheduled_call_id.clone(), ToolCallStatus::Failed, error_ref)
        }
    };
    let action = drive.resume_tool_call(request.batch_id, result, workflow_time_ms(ctx))?;
    match action {
        action @ CoreAgentAction::AppendEvents { .. } => {
            drive::commit_with_follow_ups(ctx, drive, action).await
        }
        other => anyhow::bail!("tool call resume emitted unexpected action: {other:?}"),
    }
}

/// Nobody knows how far a process call got that fails at the boundary, so the model has
/// to look before it does the same again.
fn call_boundary_failure_text(
    execution: ToolExecutionSpec,
    starts_command: bool,
    error: &impl std::fmt::Display,
) -> String {
    match execution.class {
        harness::ToolExecutionClass::Process if starts_command => format!(
            "{error}; the command may have started and is being stopped; check what it did \
             before running it again"
        ),
        harness::ToolExecutionClass::Process => {
            format!("{error}; the command goes on, and it may have received this call")
        }
        _ => error.to_string(),
    }
}

/// One call's outcome after the optional readiness wait.
enum CallOutcome {
    Completed(ToolInvocationResult),
    ActivityFailed(Box<ActivityExecutionError>),
    /// The active environment failed, closed, or stayed unready past the
    /// bounded wait; recorded as a terminal failed call with this message.
    EnvironmentUnusable(String),
}

impl CallOutcome {
    /// A start that did not succeed has no promise, so whatever it left running would
    /// belong to nobody.
    fn leaves_command_unseen(&self, scheduled_call_id: &harness::ToolCallId) -> bool {
        match self {
            Self::Completed(result) => {
                result.status != ToolCallStatus::Succeeded || result.call_id != *scheduled_call_id
            }
            Self::ActivityFailed(_) => true,
            Self::EnvironmentUnusable(_) => false,
        }
    }
}

/// Wait for the session's active environment, then run the call once more
/// with its ordinary options. The wait is its own activity so tool classes
/// keep their tight deadlines; the fast path never reaches this function.
/// Both steps race client admissions; `None` means a cancel made the call
/// obsolete.
async fn await_environment_then_redispatch(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    request: &ToolInvocationBatchRequest,
    index: usize,
    environment_id: String,
) -> anyhow::Result<Option<CallOutcome>> {
    let run_id = request.run_id;
    let batch_id = request.batch_id;
    let still_wanted =
        |state: &CoreAgentState| !control::tool_batch_abandoned(state, run_id, batch_id);
    let activity_ctx = ctx.clone();
    let readiness = activity_ctx.execute_activity(
        WorkflowActivities::await_environment_ready,
        AwaitEnvironmentReadyActivityRequest {
            session_id: request.session_id.clone(),
            environment_id: environment_id.clone(),
        },
        environment_ready_activity_options(),
    );
    let readiness =
        match control::race_activity_with_admissions(ctx, drive, readiness, still_wanted).await? {
            control::Raced::Completed(readiness) => readiness,
            control::Raced::Preempted => return Ok(None),
        };
    let outcome = match readiness {
        Ok(AwaitEnvironmentReadyActivityResult::Ready) => {
            let call = call_activity(&activity_ctx, drive.state(), request, index);
            let outcome =
                match control::race_activity_with_admissions(ctx, drive, call, still_wanted).await?
                {
                    control::Raced::Completed(outcome) => outcome,
                    control::Raced::Preempted => {
                        command_watch::give_up_start(ctx, request.started_command(index));
                        return Ok(None);
                    }
                };
            match outcome {
                Ok(ToolInvokeCallActivityResult::Completed { result }) => {
                    CallOutcome::Completed(result)
                }
                // The environment regressed between the wait and the
                // re-dispatch. Do not loop: report it.
                Ok(ToolInvokeCallActivityResult::EnvironmentNotReady { environment_id }) => {
                    CallOutcome::EnvironmentUnusable(format!(
                        "active environment {environment_id} was still not ready after the readiness wait"
                    ))
                }
                Ok(ToolInvokeCallActivityResult::NeedsApproval { .. }) => {
                    CallOutcome::EnvironmentUnusable(
                        "unexpected runtime MCP approval after environment readiness wait"
                            .to_owned(),
                    )
                }
                Err(error) => CallOutcome::ActivityFailed(Box::new(error)),
            }
        }
        Ok(AwaitEnvironmentReadyActivityResult::Failed { message }) => {
            CallOutcome::EnvironmentUnusable(format!(
                "active environment {environment_id} cannot serve this call: {message}"
            ))
        }
        Ok(AwaitEnvironmentReadyActivityResult::TimedOut { last_status }) => {
            CallOutcome::EnvironmentUnusable(format!(
                "active environment {environment_id} was still {last_status} after waiting {}s",
                crate::ENVIRONMENT_READY_WAIT.as_secs()
            ))
        }
        Err(error) => CallOutcome::ActivityFailed(Box::new(error)),
    };
    Ok(Some(outcome))
}

/// Cancellation remains cancellation: a cancelled activity records a terminal
/// cancelled call result instead of an ordinary failure.
pub(super) fn boundary_call_status(error: &ActivityExecutionError) -> ToolCallStatus {
    match error {
        ActivityExecutionError::Cancelled(_) => ToolCallStatus::Cancelled,
        _ => ToolCallStatus::Failed,
    }
}

pub(super) fn call_execution_spec(
    state: &CoreAgentState,
    tool_id: Option<&ToolId>,
) -> ToolExecutionSpec {
    tool_id
        .and_then(|id| state.tooling.tools.get(id))
        .map(|tool| tool.execution)
        .unwrap_or_default()
}

fn call_parallelism(state: &CoreAgentState, tool_id: Option<&ToolId>) -> ToolParallelism {
    tool_id
        .and_then(|id| state.tooling.tools.get(id))
        .map(|tool| tool.parallelism)
        .unwrap_or(ToolParallelism::Exclusive)
}

/// Materialize the boundary error text with bounded attempts. This path must
/// never reintroduce unlimited retries: when the bounded put fails, fall back
/// to the harness's well-known boundary-failure blob, which every runtime
/// guarantees exists.
pub(super) async fn put_boundary_error_blob(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    error: &str,
) -> BlobRef {
    let mut message = format!("tool call failed at the runtime boundary: {error}");
    if message.len() > MAX_BOUNDARY_ERROR_BYTES {
        let mut end = MAX_BOUNDARY_ERROR_BYTES;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    ctx.execute_activity(
        WorkflowActivities::put_blob,
        PutBlobRequest {
            bytes: message.into_bytes(),
        },
        boundary_error_blob_activity_options(),
    )
    .await
    .unwrap_or_else(|_| harness::tool_runtime_boundary_failure_ref())
}

pub(super) fn boundary_call_result(
    call_id: harness::ToolCallId,
    status: ToolCallStatus,
    error_ref: BlobRef,
) -> ToolInvocationResult {
    ToolInvocationResult {
        duration_ms: None,
        output_bytes: None,
        truncated: false,
        call_id: call_id.clone(),
        status,
        output_ref: None,
        model_visible_context_entries: vec![ToolInvocationResult::tool_result_context_entry(
            &call_id,
            status,
            error_ref.clone(),
        )],
        error_ref: Some(error_ref),
        effects: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use harness::ToolName;
    use harness::{BlobRef, ToolCallId, ToolInvocationRequest, ToolSpec};

    use super::*;

    fn call(name: &str, id: &str) -> ToolInvocationRequest {
        ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new(id),
            tool_id: Some(ToolId::new(if name == "await" {
                "concurrency.await"
            } else {
                name
            })),
            tool_name: ToolName::new(name),
            arguments_ref: BlobRef::from_bytes(b"{}"),
            workflow_tool: None,
            promise_control: None,
            remote_mcp: None,
            commands: Vec::new(),
        }
    }

    fn request_with(calls: Vec<ToolInvocationRequest>) -> ToolInvocationBatchRequest {
        ToolInvocationBatchRequest {
            session_id: SessionId::new("session-a"),
            run_id: harness::RunId::new(1),
            turn_id: harness::TurnId::new(1),
            batch_id: harness::ToolBatchId::new(1),
            promise_id_base: 1,
            workspace_attachments: Vec::new(),
            environment: None,
            environment_use: None,
            agents_policy: None,
            universe_policy: None,
            models_policy: Default::default(),
            code_mode_policy: None,
            calls,
        }
    }

    #[test]
    fn only_a_process_call_says_what_may_have_happened_to_its_command() {
        let text = |class, starts| {
            call_boundary_failure_text(ToolExecutionSpec::new(class, true), starts, &"worker lost")
        };
        assert_eq!(
            text(harness::ToolExecutionClass::Process, true),
            "worker lost; the command may have started and is being stopped; check what it did \
             before running it again"
        );
        assert_eq!(
            text(harness::ToolExecutionClass::Process, false),
            "worker lost; the command goes on, and it may have received this call"
        );
        for class in [
            harness::ToolExecutionClass::Interactive,
            harness::ToolExecutionClass::RemoteInteractive,
            harness::ToolExecutionClass::ModelCall,
            harness::ToolExecutionClass::Bulk,
        ] {
            assert_eq!(text(class, false), "worker lost");
        }
    }

    fn state_with_tools(specs: Vec<(&str, ToolParallelism)>) -> CoreAgentState {
        let mut state = CoreAgentState::default();
        for (name, parallelism) in specs {
            state.tooling.tools.insert(
                ToolId::new(name),
                ToolSpec {
                    id: ToolId::new(name),
                    kind: harness::ToolKind::Function(harness::FunctionToolSpec {
                        description_ref: None,
                        input_schema_ref: BlobRef::from_bytes(b"{}"),
                        output_schema_ref: None,
                        strict: None,
                        provider_options_ref: None,
                    }),
                    parallelism,
                    execution: ToolExecutionSpec::default(),
                },
            );
        }
        state
    }

    fn workflow_call(name: &str, id: &str) -> ToolInvocationRequest {
        let tool = ToolSpec {
            id: ToolId::new(name),
            kind: harness::ToolKind::Function(harness::FunctionToolSpec {
                description_ref: None,
                input_schema_ref: BlobRef::from_bytes(b"{}"),
                output_schema_ref: None,
                strict: None,
                provider_options_ref: None,
            }),
            parallelism: ToolParallelism::Exclusive,
            execution: ToolExecutionSpec::default(),
        };
        let definition = harness::WorkflowToolDefinition {
            workflow_tool_id: harness::WorkflowToolId::new(name),
            schema_revision: 1,
            semantic_type: format!("test.{name}.v1"),
            tool,
        };
        ToolInvocationRequest {
            workflow_tool: Some(harness::WorkflowToolCallRuntime::v1(
                harness::WorkflowToolBinding::admit(
                    uuid::Uuid::from_u128(7),
                    definition,
                    harness::WorkflowToolTarget::Bound {
                        receiver: harness::WorkflowEndpointRef {
                            workflow_id: format!("receiver-{name}"),
                            workflow_kind: "test.worker".to_owned(),
                        },
                        dispatch: harness::BoundWorkflowToolDispatch::Push,
                    },
                    harness::WorkflowToolCompletion::Accepted,
                )
                .expect("test binding"),
                0,
            )),
            ..call(name, id)
        }
    }

    #[test]
    fn ordinary_calls_run_first_and_the_rest_waits_for_the_batch_activity() {
        let state = state_with_tools(vec![
            ("read_file", ToolParallelism::ParallelSafe),
            ("grep", ToolParallelism::ParallelSafe),
        ]);
        let request = request_with(vec![
            call("read_file", "call_read"),
            workflow_call("agent_delegate", "call_delegate"),
            call("grep", "call_grep"),
            call("await", "call_await"),
            call("write_file", "call_write"),
        ]);
        assert_eq!(
            execution_groups(&state, &request),
            vec![vec![0, 2], vec![4]]
        );
        // Calls run by index into the whole dispatch, so sibling rules still see
        // the calls that wait.
        assert_eq!(
            request
                .call_request(0, ToolExecutionSpec::default())
                .expect("first call")
                .sibling_tool_ids,
            ["agent_delegate", "concurrency.await", "grep", "write_file"].map(ToolId::new)
        );
    }

    #[test]
    fn a_dispatch_of_only_await_and_workflow_tools_has_no_per_call_groups() {
        let state = state_with_tools(Vec::new());
        assert!(
            execution_groups(
                &state,
                &request_with(vec![
                    workflow_call("agent_delegate", "call_delegate"),
                    call("await", "call_await"),
                ])
            )
            .is_empty()
        );
    }

    #[test]
    fn execution_groups_run_parallel_safe_runs_together_and_exclusive_alone() {
        let state = state_with_tools(vec![
            ("read_file", ToolParallelism::ParallelSafe),
            ("grep", ToolParallelism::ParallelSafe),
            ("write_file", ToolParallelism::Exclusive),
        ]);
        let request = request_with(vec![
            call("read_file", "call_1"),
            call("grep", "call_2"),
            call("write_file", "call_3"),
            call("read_file", "call_4"),
        ]);

        assert_eq!(
            execution_groups(&state, &request),
            vec![vec![0, 1], vec![2], vec![3]]
        );
    }

    #[test]
    fn unknown_tools_default_to_exclusive_execution() {
        let state = state_with_tools(Vec::new());
        let request = request_with(vec![call("mystery", "call_1"), call("mystery", "call_2")]);

        assert_eq!(execution_groups(&state, &request), vec![vec![0], vec![1]]);
    }
}
