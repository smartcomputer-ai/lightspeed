//! Substrate-neutral CoreAgent drive machine.
//!
//! The drive machine owns deterministic CoreAgent state and decides the next
//! action required to make progress. It does not perform async I/O, call
//! providers, invoke tools, or write storage. Local runtimes and workflow
//! substrates fulfill emitted actions and resume the drive with committed
//! entries or execution results.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const AWAIT_TOOL_ID: &str = "concurrency.await";
pub const CANCEL_TOOL_ID: &str = "concurrency.cancel";
pub const DETACH_TOOL_ID: &str = "concurrency.detach";
pub const SLEEP_TOOL_ID: &str = "concurrency.sleep";
pub const MCP_FIND_TOOLS_TOOL_ID: &str = "mcp.find_tools";
pub const MCP_CALL_TOOL_ID: &str = "mcp.call";

use crate::{
    AwaitMode, AwaitOutcome, AwaitSpec, BlobRef, CodecError, CommandError,
    ContextCompactionRequest, ContextCompactionResult, ContextEntryInput, ContextEntryKind,
    ContextEntrySource, ContextEvent, ContextMessageRole, CoreAgentCodec, CoreAgentEntry,
    CoreAgentEvent, CoreAgentEventProposal, CoreAgentJoins, CoreAgentState, CoreAgentStatus,
    DomainError, EventSeq, InteractionEvent, InteractionId, InteractionRequest, LlmFinish,
    LlmGenerationRequest, LlmGenerationResult, LlmGenerationStatus, PlanningError, PromiseEvent,
    PromiseId, PromiseOwnership, PromiseStatus, RunEvent, RuntimeMcpApprovalRequest, SessionId,
    SessionPosition, ToolBatchId, ToolBatchOutcome, ToolBatchSuspension, ToolBatchUnparkOutput,
    ToolCallId, ToolCallResult, ToolCallStatus, ToolEvent, ToolInvocationBatchRequest,
    ToolInvocationBatchResult, ToolInvocationRequest, ToolInvocationResult, TurnEvent, TurnOutcome,
    UnparkToolBatchCommand,
    core::components::context::context_entries_from_inputs,
    session::{StoredSessionEntry, UncommittedStoredEvent},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum CoreAgentAction {
    AppendEvents {
        expected_head: Option<SessionPosition>,
        events: Vec<UncommittedStoredEvent>,
    },
    GenerateLlm {
        request: LlmGenerationRequest,
    },
    CompactContext {
        request: ContextCompactionRequest,
    },
    InvokeTools {
        request: ToolInvocationBatchRequest,
    },
    Idle,
    Closed,
    StepLimitReached,
}

pub struct CoreAgentDrive {
    session_id: SessionId,
    state: CoreAgentState,
    steps_taken: usize,
}

impl CoreAgentDrive {
    pub fn from_replayed(session_id: SessionId, state: CoreAgentState) -> Self {
        Self {
            session_id,
            state,
            steps_taken: 0,
        }
    }

    pub fn admit_command(
        &mut self,
        command: crate::CoreAgentCommand,
        observed_at_ms: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        let proposals = crate::core::admit::admit_command(&self.state, command, observed_at_ms)?;
        self.append_action(proposals, observed_at_ms)
    }

    pub fn next_action(
        &mut self,
        observed_at_ms: u64,
        max_steps: usize,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        self.next_action_with_limit(observed_at_ms, Some(max_steps))
    }

    /// Plan the next action without an orchestration-step ceiling.
    ///
    /// Hosted runtimes use this entry point because model, tool, compaction,
    /// and append transitions are ordinary progress. Bounded runners can keep
    /// using [`Self::next_action`] when a step budget is an explicit product
    /// or test policy.
    pub fn next_action_unbounded(
        &mut self,
        observed_at_ms: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        self.next_action_with_limit(observed_at_ms, None)
    }

    fn next_action_with_limit(
        &mut self,
        observed_at_ms: u64,
        max_steps: Option<usize>,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        if self
            .state
            .runs
            .active
            .as_ref()
            .is_some_and(crate::ActiveRun::needs_preparation)
        {
            return Ok(CoreAgentAction::Idle);
        }
        let proposals = crate::core::planning::plan_next(&self.state)?;
        if !proposals.is_empty() {
            if !self.increment_steps(max_steps) {
                return Ok(CoreAgentAction::StepLimitReached);
            }
            return self.append_action(proposals, observed_at_ms);
        }

        if let Some(request) = next_generation_request(&self.session_id, &self.state)? {
            if !self.increment_steps(max_steps) {
                return Ok(CoreAgentAction::StepLimitReached);
            }
            return Ok(CoreAgentAction::GenerateLlm { request });
        }

        if let Some(request) = next_context_compaction_request(&self.session_id, &self.state)? {
            if !self.increment_steps(max_steps) {
                return Ok(CoreAgentAction::StepLimitReached);
            }
            return Ok(CoreAgentAction::CompactContext { request });
        }

        if let Some(request) = next_tool_batch_request(&self.session_id, &self.state)? {
            if !self.increment_steps(max_steps) {
                return Ok(CoreAgentAction::StepLimitReached);
            }
            return Ok(CoreAgentAction::InvokeTools { request });
        }

        Ok(classify_core_agent_action(&self.state))
    }

    pub fn resume_appended(
        &mut self,
        entries: Vec<StoredSessionEntry>,
    ) -> Result<Vec<CoreAgentEntry>, CoreAgentDriveError> {
        let decoded = entries
            .iter()
            .map(|entry| CoreAgentCodec.decode_entry(entry))
            .collect::<Result<Vec<_>, _>>()?;
        for entry in &decoded {
            crate::core::apply::apply_event(&mut self.state, entry)?;
        }
        Ok(decoded)
    }

    pub fn resume_generation(
        &mut self,
        result: LlmGenerationResult,
        observed_at_ms: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        let proposals = generation_result_proposals(&self.state, result)?;
        self.append_action(proposals, observed_at_ms)
    }

    pub fn resume_context_compaction(
        &mut self,
        result: ContextCompactionResult,
        observed_at_ms: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        if result.session_id != self.session_id {
            return Err(DomainError::InvariantViolation(format!(
                "context compaction result session {} does not match drive session {}",
                result.session_id, self.session_id
            ))
            .into());
        }
        let proposals = context_compaction_result_proposals(&self.state, result)?;
        self.append_action(proposals, observed_at_ms)
    }

    pub fn resume_tool_batch(
        &mut self,
        result: ToolInvocationBatchResult,
        observed_at_ms: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        let proposals = tool_batch_result_proposals(&self.session_id, &self.state, result)?;
        self.append_action(proposals, observed_at_ms)
    }

    /// Accept one terminal call result of the active tool batch.
    ///
    /// Per-call completion is the harness contract for progressive batches:
    /// each terminal result appends durably on its own, a failed call never
    /// re-runs a completed sibling, and the batch completes when its last
    /// call turns terminal.
    pub fn resume_tool_call(
        &mut self,
        batch_id: ToolBatchId,
        result: ToolInvocationResult,
        observed_at_ms: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        let active_run = self.state.runs.active.as_ref().ok_or_else(|| {
            DomainError::InvariantViolation("tool call result requires an active run".into())
        })?;
        if active_run.active_tool_batch_id != Some(batch_id) {
            return Err(DomainError::InvariantViolation(
                "tool call result does not match active tool batch".into(),
            )
            .into());
        }
        let batch = active_run.tool_batches.get(&batch_id).ok_or_else(|| {
            DomainError::InvariantViolation(format!("tool batch {} is missing", batch_id))
        })?;
        let result = ToolInvocationBatchResult {
            run_id: batch.run_id,
            turn_id: batch.turn_id,
            batch_id: batch.batch_id,
            results: vec![result],
        };
        self.resume_tool_batch(result, observed_at_ms)
    }

    /// Park the run on one or more runtime MCP calls of the active batch that
    /// need a run-owned decision. All requests and the single park append as
    /// one action: a run parks once per dispatch, however many calls are
    /// gated, and unparks only when every decision has landed.
    pub fn request_runtime_mcp_approvals(
        &mut self,
        batch_id: ToolBatchId,
        approvals: Vec<RuntimeMcpApprovalRequest>,
        observed_at_ms: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        let proposals = self.runtime_mcp_approval_proposals(batch_id, approvals)?;
        self.append_action(proposals, observed_at_ms)
    }

    fn runtime_mcp_approval_proposals(
        &self,
        batch_id: ToolBatchId,
        approvals: Vec<RuntimeMcpApprovalRequest>,
    ) -> Result<Vec<CoreAgentEventProposal>, CoreAgentDriveError> {
        if approvals.is_empty() {
            return Err(DomainError::InvariantViolation(
                "runtime MCP approval park requires at least one gated call".into(),
            )
            .into());
        }
        let active_run = self.state.runs.active.as_ref().ok_or_else(|| {
            DomainError::InvariantViolation("runtime MCP approval requires an active run".into())
        })?;
        let batch = active_run.tool_batches.get(&batch_id).ok_or_else(|| {
            DomainError::InvariantViolation(format!("tool batch {batch_id} is missing"))
        })?;
        if active_run.active_tool_batch_id != Some(batch_id) {
            return Err(DomainError::InvariantViolation(
                "runtime MCP approval does not match the active tool batch".into(),
            )
            .into());
        }
        let mut seen = BTreeSet::new();
        for approval in &approvals {
            let pending = batch.calls.iter().any(|call| {
                call.call.call_id == approval.call_id
                    && call.status == crate::ToolCallStatus::Pending
            });
            if !pending || !seen.insert(approval.call_id.clone()) {
                return Err(DomainError::InvariantViolation(
                    "runtime MCP approval does not match a pending active call".into(),
                )
                .into());
            }
        }
        let mut next = self.state.id_cursors.last_interaction_id;
        let mut proposals = Vec::with_capacity(approvals.len() + 1);
        for RuntimeMcpApprovalRequest { call_id, subject } in approvals {
            next = next.checked_add(1).ok_or_else(|| {
                DomainError::InvariantViolation("approval id cursor exhausted".into())
            })?;
            let interaction_id = crate::InteractionId::new(format!("interaction_{next}"));
            proposals.push(CoreAgentEventProposal::new(
                CoreAgentJoins {
                    run_id: Some(batch.run_id),
                    turn_id: Some(batch.turn_id),
                    tool_batch_id: Some(batch.batch_id),
                    tool_call_id: Some(call_id.clone()),
                    ..CoreAgentJoins::default()
                },
                CoreAgentEvent::Interaction(crate::InteractionEvent::Requested {
                    interaction: crate::InteractionRequest {
                        interaction_id,
                        run_id: batch.run_id,
                        kind: crate::InteractionKind::Approval,
                        fields: Vec::new(),
                        subject,
                        continuation: crate::InteractionContinuation::RuntimeMcp {
                            batch_id,
                            call_id,
                        },
                    },
                }),
            ));
        }
        proposals.push(CoreAgentEventProposal::new(
            CoreAgentJoins {
                run_id: Some(batch.run_id),
                turn_id: Some(batch.turn_id),
                tool_batch_id: Some(batch.batch_id),
                ..CoreAgentJoins::default()
            },
            CoreAgentEvent::Interaction(crate::InteractionEvent::RunParked {
                run_id: batch.run_id,
            }),
        ));
        Ok(proposals)
    }

    pub fn resume_tool_batch_outcome(
        &mut self,
        outcome: ToolBatchOutcome,
        observed_at_ms: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        match outcome {
            ToolBatchOutcome::Completed { result } => {
                self.resume_tool_batch(result, observed_at_ms)
            }
            ToolBatchOutcome::Parked {
                batch_id,
                call_id,
                completed_results,
                spec,
            } => self.park_tool_batch(batch_id, call_id, completed_results, spec, observed_at_ms),
        }
    }

    pub fn park_tool_batch(
        &mut self,
        batch_id: ToolBatchId,
        call_id: ToolCallId,
        completed_results: Vec<ToolInvocationResult>,
        spec: AwaitSpec,
        observed_at_ms: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        let proposals = tool_batch_parked_proposals(
            &self.session_id,
            &self.state,
            batch_id,
            call_id,
            completed_results,
            spec,
        )?;
        self.append_action(proposals, observed_at_ms)
    }

    pub fn state(&self) -> &CoreAgentState {
        &self.state
    }

    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub fn head(&self) -> Option<&SessionPosition> {
        self.state.reduced_to.as_ref()
    }

    fn append_action(
        &self,
        proposals: Vec<CoreAgentEventProposal>,
        observed_at_ms: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        if proposals.is_empty() {
            return Ok(classify_core_agent_action(&self.state));
        }
        let proposals = with_run_terminal_side_effects(&self.state, proposals);
        let events = proposals
            .into_iter()
            .map(|proposal| proposal.into_uncommitted(observed_at_ms))
            .map(|event| CoreAgentCodec.encode_uncommitted(&event))
            .collect::<Result<Vec<_>, _>>()?;
        self.dry_run_append(&events)?;
        Ok(CoreAgentAction::AppendEvents {
            expected_head: self.state.reduced_to.clone(),
            events,
        })
    }

    /// Reduce a batch on a scratch state exactly as `resume_appended` will once
    /// it is durable. The store does not reduce, and every later read of the
    /// session does, so an event the reducer refuses must never get that far:
    /// one committed refusal leaves a log that can no longer be loaded.
    fn dry_run_append(&self, events: &[UncommittedStoredEvent]) -> Result<(), CoreAgentDriveError> {
        let mut state = self.state.clone();
        for event in events {
            let entry = CoreAgentEntry {
                position: SessionPosition {
                    seq: EventSeq::new(
                        state
                            .reduced_to
                            .as_ref()
                            .map_or(1, |position| position.seq.as_u64().saturating_add(1)),
                    ),
                },
                observed_at_ms: event.observed_at_ms,
                joins: CoreAgentCodec.decode_joins(&event.joins)?,
                event: CoreAgentCodec.decode_event(&event.event)?,
            };
            crate::core::apply::apply_event(&mut state, &entry)?;
        }
        Ok(())
    }

    fn increment_steps(&mut self, max_steps: Option<usize>) -> bool {
        if max_steps.is_some_and(|max_steps| self.steps_taken >= max_steps) {
            return false;
        }
        self.steps_taken = self.steps_taken.saturating_add(1);
        true
    }
}

fn with_run_terminal_side_effects(
    state: &CoreAgentState,
    proposals: Vec<CoreAgentEventProposal>,
) -> Vec<CoreAgentEventProposal> {
    let mut output = Vec::with_capacity(proposals.len());
    let mut cancelled = BTreeSet::<PromiseId>::new();
    for proposal in proposals {
        let terminal_run_id = terminal_run_id_for_proposal(&proposal);
        output.push(proposal.clone());
        let Some(run_id) = terminal_run_id else {
            continue;
        };
        for promise in state.promises.pending_for_run(run_id) {
            if promise.status != PromiseStatus::Pending
                || !cancelled.insert(promise.promise_id.clone())
            {
                continue;
            }
            output.push(CoreAgentEventProposal::new(
                CoreAgentJoins {
                    run_id: Some(run_id),
                    ..CoreAgentJoins::default()
                },
                CoreAgentEvent::Promise(PromiseEvent::Cancelled {
                    promise_id: promise.promise_id.clone(),
                }),
            ));
        }
    }
    output
}

fn terminal_run_id_for_proposal(proposal: &CoreAgentEventProposal) -> Option<crate::RunId> {
    match &proposal.event {
        CoreAgentEvent::Run(
            RunEvent::Completed { run_id, .. }
            | RunEvent::Failed { run_id, .. }
            | RunEvent::Cancelled { run_id }
            | RunEvent::ForceCancelled { run_id },
        ) => Some(*run_id),
        CoreAgentEvent::Run(RunEvent::QueuedCancelled { .. }) => None,
        _ => None,
    }
}

#[derive(Debug, Error)]
pub enum CoreAgentDriveError {
    #[error(transparent)]
    Command(#[from] CommandError),

    #[error(transparent)]
    Codec(#[from] CodecError),

    #[error(transparent)]
    Domain(#[from] DomainError),

    #[error(transparent)]
    Planning(#[from] PlanningError),
}

impl CoreAgentDriveError {
    /// The harness's own words when it refused a step because of what the session
    /// holds. These come from admission, planning or the dry run, before anything is
    /// appended, and the same state refuses again on every attempt. Every other
    /// error is about getting data in or out, not about the session's content.
    pub fn refusal_message(&self) -> Option<&str> {
        match self {
            Self::Domain(error) | Self::Command(CommandError::Domain(error)) => {
                Some(error.message())
            }
            Self::Planning(PlanningError::Domain(error)) => Some(error.message()),
            Self::Planning(PlanningError::Rejected(message)) => Some(message),
            Self::Command(CommandError::Rejected(_)) | Self::Codec(_) => None,
        }
    }
}

pub fn classify_core_agent_action(state: &CoreAgentState) -> CoreAgentAction {
    if state.lifecycle.status == CoreAgentStatus::Closed {
        CoreAgentAction::Closed
    } else {
        CoreAgentAction::Idle
    }
}

pub fn next_generation_request(
    session_id: &SessionId,
    state: &CoreAgentState,
) -> Result<Option<LlmGenerationRequest>, DomainError> {
    let Some(active_run) = state.runs.active.as_ref() else {
        return Ok(None);
    };
    // A cancelling run never asks the runtime for work; the turn planner
    // cancels its open turn instead.
    if active_run.status != crate::RunStatus::Running {
        return Ok(None);
    }
    let Some(turn_id) = active_run.active_turn_id else {
        return Ok(None);
    };
    let turn = active_run.turns.get(&turn_id).ok_or_else(|| {
        DomainError::InvariantViolation(format!("active turn {} is missing", turn_id))
    })?;
    if turn.status != crate::TurnStatus::GenerationPending {
        return Ok(None);
    }
    let planned = turn.planned_request.as_ref().ok_or_else(|| {
        DomainError::InvariantViolation(
            "generation-pending turn is missing planned request metadata".into(),
        )
    })?;
    let request = crate::core::components::llm::build_planned_llm_request(
        state, active_run, turn_id, planned,
    )?;
    Ok(Some(LlmGenerationRequest {
        session_id: session_id.clone(),
        run_id: active_run.run_id,
        turn_id,
        request,
    }))
}

pub fn next_context_compaction_request(
    session_id: &SessionId,
    state: &CoreAgentState,
) -> Result<Option<ContextCompactionRequest>, DomainError> {
    if state.lifecycle.status != CoreAgentStatus::Open || !state.context.compaction.is_pending() {
        return Ok(None);
    }
    let request =
        crate::core::components::llm::build_context_compaction_task(state).map_err(|error| {
            match error {
                PlanningError::Domain(error) => error,
                error => DomainError::InvariantViolation(error.to_string()),
            }
        })?;
    Ok(Some(ContextCompactionRequest {
        session_id: session_id.clone(),
        request,
    }))
}

pub fn generation_result_proposals(
    state: &CoreAgentState,
    result: LlmGenerationResult,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    let active_run = state
        .runs
        .active
        .as_ref()
        .ok_or_else(|| DomainError::InvariantViolation("no active run".into()))?;
    if active_run.run_id != result.run_id || active_run.active_turn_id != Some(result.turn_id) {
        return Err(DomainError::InvariantViolation(
            "llm generation result does not match active turn".into(),
        ));
    }
    let overflow = result.facts.finish == LlmFinish::ContextLimit;
    let outcome = turn_outcome_for_generation_result(&result);
    let context_entries = if overflow {
        Vec::new()
    } else {
        context_entries_from_llm_result(state, &result, &outcome)?
    };
    let approval_requests = if overflow {
        Vec::new()
    } else {
        result.facts.approval_requests.clone()
    };
    let joins = CoreAgentJoins {
        run_id: Some(result.run_id),
        turn_id: Some(result.turn_id),
        ..CoreAgentJoins::default()
    };

    let mut proposals = Vec::new();
    if !context_entries.is_empty() {
        proposals.push(CoreAgentEventProposal::new(
            joins.clone(),
            CoreAgentEvent::Context(ContextEvent::entries_applied(
                state.context.revision,
                context_entries,
            )),
        ));
    }
    proposals.push(CoreAgentEventProposal::new(
        joins.clone(),
        CoreAgentEvent::Turn(TurnEvent::GenerationCompleted {
            turn_id: result.turn_id,
            run_id: result.run_id,
            status: result.status,
            facts: result.facts,
        }),
    ));
    let mut next_approval_id = state.id_cursors.last_interaction_id;
    for observed in &approval_requests {
        next_approval_id = next_approval_id.checked_add(1).ok_or_else(|| {
            DomainError::InvariantViolation("approval id cursor exhausted".to_owned())
        })?;
        proposals.push(CoreAgentEventProposal::new(
            joins.clone(),
            CoreAgentEvent::Interaction(InteractionEvent::Requested {
                interaction: InteractionRequest {
                    interaction_id: InteractionId::new(format!("interaction_{next_approval_id}")),
                    run_id: result.run_id,
                    kind: crate::InteractionKind::Approval,
                    fields: Vec::new(),
                    subject: observed.subject.clone(),
                    continuation: observed.continuation.clone(),
                },
            }),
        ));
    }
    proposals.push(CoreAgentEventProposal::new(
        joins,
        CoreAgentEvent::Turn(TurnEvent::Completed {
            turn_id: result.turn_id,
            outcome,
        }),
    ));
    Ok(proposals)
}

fn turn_outcome_for_generation_result(result: &LlmGenerationResult) -> TurnOutcome {
    match &result.status {
        LlmGenerationStatus::Cancelled => TurnOutcome::Cancelled,
        LlmGenerationStatus::Failed => TurnOutcome::Failed {
            failure_ref: result.failure_ref.clone(),
        },
        LlmGenerationStatus::Rejected if result.facts.finish == LlmFinish::ContextLimit => {
            TurnOutcome::ContextLimit {
                failure_ref: result.failure_ref.clone(),
            }
        }
        LlmGenerationStatus::Rejected => TurnOutcome::Rejected {
            failure_ref: result.failure_ref.clone(),
            entry_ids: result.rejected_entry_ids.clone(),
        },
        LlmGenerationStatus::Succeeded => match result.facts.finish {
            // The calls decide, not the provider's label: a chat-completions
            // backend answering a forced tool choice reports `stop`, and those
            // calls still have to run and be answered.
            LlmFinish::ToolCalls | LlmFinish::Stop | LlmFinish::Unknown
                if !result.facts.tool_calls.is_empty() =>
            {
                if generated_tool_calls_are_usable(result) {
                    TurnOutcome::ToolCallsQueued
                } else {
                    TurnOutcome::Failed {
                        failure_ref: Some(crate::unusable_tool_calls_failure_ref()),
                    }
                }
            }
            LlmFinish::ToolCalls | LlmFinish::Stop | LlmFinish::Unknown
                if !result.facts.approval_requests.is_empty() =>
            {
                TurnOutcome::ApprovalsRequested
            }
            // Nothing to run and nothing to decide. Another turn would send the
            // same request again.
            LlmFinish::ToolCalls => TurnOutcome::Failed {
                failure_ref: Some(crate::unusable_tool_calls_failure_ref()),
            },
            LlmFinish::ContextLimit => TurnOutcome::ContextLimit {
                failure_ref: result.failure_ref.clone(),
            },
            LlmFinish::Cancelled => TurnOutcome::Cancelled,
            // A content filter (a provider refusal) and an output-cap cut-off
            // are terminal for the turn: the provider did not finish serving
            // the request, so the run fails with the adapter's reason instead
            // of completing as an empty or partial answer. The result's
            // context entries (a truncated turn's partial text) are still
            // applied above, so the user sees what was produced.
            LlmFinish::Failed | LlmFinish::ContentFilter | LlmFinish::Length => {
                TurnOutcome::Failed {
                    failure_ref: result.failure_ref.clone(),
                }
            }
            LlmFinish::Stop | LlmFinish::Unknown => TurnOutcome::FinalOutput {
                output: final_output(&result.context_entries),
            },
        },
    }
}

/// Every call runs under its own id and every generated call entry has a call to
/// run. A batch keyed on anything less could never be answered, and an unanswered
/// call in context is refused by providers on every later request.
fn generated_tool_calls_are_usable(result: &LlmGenerationResult) -> bool {
    let mut calls = BTreeSet::new();
    let mut entries = BTreeSet::new();
    result
        .facts
        .tool_calls
        .iter()
        .all(|call| calls.insert(&call.call_id))
        && result
            .context_entries
            .iter()
            .all(|entry| match &entry.kind {
                ContextEntryKind::ToolCall { call_id, .. } => {
                    calls.contains(call_id) && entries.insert(call_id)
                }
                _ => true,
            })
}

fn context_entries_from_llm_result(
    state: &CoreAgentState,
    result: &LlmGenerationResult,
    outcome: &TurnOutcome,
) -> Result<Vec<crate::ContextEntry>, DomainError> {
    // Only a turn that queues its calls will answer them, so only that turn may
    // put them in context. Reasoning and provider entries stay either way.
    let keep_tool_calls = *outcome == TurnOutcome::ToolCallsQueued;
    context_entries_from_inputs(
        state,
        result
            .context_entries
            .iter()
            .filter(|entry| {
                keep_tool_calls || !matches!(entry.kind, ContextEntryKind::ToolCall { .. })
            })
            .cloned()
            .map(|entry| {
                (
                    None,
                    source_for_llm_context_entry(result.run_id, result.turn_id, &entry),
                    entry,
                )
            })
            .collect(),
    )
}

fn source_for_llm_context_entry(
    run_id: crate::RunId,
    turn_id: crate::TurnId,
    entry: &ContextEntryInput,
) -> ContextEntrySource {
    match &entry.kind {
        ContextEntryKind::ReasoningState => ContextEntrySource::Reasoning { run_id, turn_id },
        _ => ContextEntrySource::AssistantOutput { run_id, turn_id },
    }
}

fn final_output(context_entries: &[ContextEntryInput]) -> Option<crate::ContentRef> {
    context_entries
        .iter()
        .rev()
        .find_map(|entry| match entry.kind {
            ContextEntryKind::Message {
                role: ContextMessageRole::Assistant,
            } => Some(entry.content.clone()),
            _ => None,
        })
}

pub fn context_compaction_result_proposals(
    state: &CoreAgentState,
    result: ContextCompactionResult,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    let plan = state.context.compaction.pending_plan().ok_or_else(|| {
        DomainError::InvariantViolation(
            "context compaction result received without pending request".to_owned(),
        )
    })?;
    if result.context_revision != state.context.revision {
        return Err(DomainError::InvariantViolation(format!(
            "context compaction result revision {} does not match active context revision {}",
            result.context_revision, state.context.revision
        )));
    }
    if result.status == crate::ContextCompactionStatus::Succeeded
        && result.context_entries.is_empty()
    {
        return Err(DomainError::InvariantViolation(
            "successful compaction has no usable context".into(),
        ));
    }
    if result.status == crate::ContextCompactionStatus::Failed && !result.context_entries.is_empty()
    {
        return Err(DomainError::InvariantViolation(
            "failed compaction cannot replace context".into(),
        ));
    }
    let mut proposals = Vec::new();
    let mut base_revision = state.context.revision;
    if result.status == crate::ContextCompactionStatus::Succeeded {
        proposals.push(CoreAgentEventProposal::new(
            CoreAgentJoins::default(),
            CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                base_revision,
                entry_ids: plan.covered_entry_ids.clone(),
                reason: crate::ContextRemovalReason::ProviderCompacted,
            }),
        ));
        base_revision += 1;
    }
    if !result.context_entries.is_empty() {
        let entries = context_entries_from_inputs(
            state,
            result
                .context_entries
                .iter()
                .cloned()
                .map(|entry| {
                    (
                        None,
                        ContextEntrySource::Runtime {
                            label: crate::core::components::context::STANDALONE_COMPACTION_SOURCE
                                .to_owned(),
                        },
                        entry,
                    )
                })
                .collect(),
        )?;
        proposals.push(CoreAgentEventProposal::new(
            CoreAgentJoins::default(),
            CoreAgentEvent::Context(ContextEvent::entries_applied(base_revision, entries)),
        ));
        base_revision = base_revision.checked_add(1).ok_or_else(|| {
            DomainError::InvariantViolation("context revision exhausted".to_owned())
        })?;
    }
    proposals.push(CoreAgentEventProposal::new(
        CoreAgentJoins::default(),
        CoreAgentEvent::Context(ContextEvent::CompactionFinished {
            usage: result.usage,
            calls: result.calls,
            base_revision,
            status: result.status,
            failure_ref: result.failure_ref.clone(),
        }),
    ));
    if result.status == crate::ContextCompactionStatus::Failed
        && plan.trigger == crate::ContextCompactionTrigger::ContextLimit
        && let Some(run) = &state.runs.active
    {
        // This failure skips the run planner, so it writes down accepted steering
        // itself, as that planner does before an ordinary failure.
        let steering = crate::core::components::context::missing_steering_entries(state)?;
        if run.status == crate::RunStatus::Running && !steering.is_empty() {
            proposals.push(CoreAgentEventProposal::new(
                CoreAgentJoins {
                    run_id: Some(run.run_id),
                    ..Default::default()
                },
                CoreAgentEvent::Context(ContextEvent::entries_applied(
                    // `CompactionFinished` above moved the revision by one.
                    base_revision + 1,
                    steering,
                )),
            ));
        }
        proposals.push(CoreAgentEventProposal::new(
            CoreAgentJoins {
                run_id: Some(run.run_id),
                ..Default::default()
            },
            CoreAgentEvent::Run(crate::RunEvent::Failed {
                run_id: run.run_id,
                failure: crate::RunFailure {
                    kind: crate::RunFailureKind::ContextFailure,
                    message_ref: result
                        .failure_ref
                        .or_else(|| Some(crate::context_limit_failure_ref())),
                    entry_ids: Vec::new(),
                },
            }),
        ));
    }
    Ok(proposals)
}

pub fn next_tool_batch_request(
    session_id: &SessionId,
    state: &CoreAgentState,
) -> Result<Option<ToolInvocationBatchRequest>, DomainError> {
    let Some(active_run) = state.runs.active.as_ref() else {
        return Ok(None);
    };
    // A cancelling run never asks the runtime for work; the tooling planner
    // cancels its pending calls instead.
    if active_run.status != crate::RunStatus::Running {
        return Ok(None);
    }
    let Some(batch_id) = active_run.active_tool_batch_id else {
        return Ok(None);
    };
    let batch = active_run.tool_batches.get(&batch_id).ok_or_else(|| {
        DomainError::InvariantViolation(format!("active tool batch {} is missing", batch_id))
    })?;
    if active_run
        .parked_tool_batch
        .as_ref()
        .is_some_and(|parked| parked.batch_id == batch_id)
    {
        return Ok(None);
    }
    let calls = batch
        .calls
        .iter()
        .filter(|call| call.status == ToolCallStatus::Pending)
        .map(|call| call.call.clone())
        .collect::<Vec<_>>();
    if calls.is_empty() {
        return Ok(None);
    }
    // Earlier dispatches of this batch may have minted already, and positions in
    // the pending list say nothing about them.
    let promise_id_base = batch
        .promise_id_base
        .max(state.id_cursors.last_promise_id.saturating_add(1));
    tool_invocation_request(
        state,
        session_id,
        batch.run_id,
        batch.turn_id,
        batch.batch_id,
        promise_id_base,
        &calls,
    )
    .map(Some)
}

/// Shared materialization for model-origin and code-tool-origin tool calls.
#[allow(clippy::too_many_arguments)]
pub(crate) fn tool_invocation_request(
    state: &CoreAgentState,
    session_id: &SessionId,
    run_id: crate::RunId,
    turn_id: crate::TurnId,
    batch_id: ToolBatchId,
    promise_id_base: u64,
    observed_calls: &[crate::ObservedToolCall],
) -> Result<ToolInvocationBatchRequest, DomainError> {
    let active_run = state
        .runs
        .active
        .as_ref()
        .filter(|run| run.run_id == run_id)
        .ok_or_else(|| {
            DomainError::InvariantViolation("tool invocation requires its active run".to_owned())
        })?;
    let calls = observed_calls
        .iter()
        .map(|call| {
            let workflow_tool = call
                .tool_id()
                .and_then(|id| state.workflow_tools.binding_for_tool_id(id))
                .map(|binding| {
                    crate::WorkflowToolCallRuntime::v1(
                        binding.clone(),
                        state.workflow_tools.in_flight_invocation_count(
                            &state.promises,
                            run_id,
                            &binding.definition.workflow_tool_id,
                        ),
                    )
                });
            // Runtime MCP routing is decided here, once per dispatch, including
            // the run-owned approval decision, if any.
            let remote_mcp = crate::remote_mcp_call_runtime(state, batch_id, call);
            ToolInvocationRequest {
                builtin: call
                    .tool_id()
                    .and_then(|id| state.tooling.tools.get(id))
                    .and_then(|tool| match &tool.kind {
                        crate::ToolKind::Builtin(spec) => Some(crate::BuiltinToolCallRuntime {
                            spec: spec.clone(),
                            model: active_run
                                .run_config
                                .model_override
                                .clone()
                                .or_else(|| {
                                    state
                                        .lifecycle
                                        .config
                                        .as_ref()
                                        .map(|config| config.model.clone())
                                })
                                .expect("active run has a configured model"),
                        }),
                        _ => None,
                    }),
                call_id: call.call_id.clone(),
                tool_id: call.tool_id().cloned(),
                tool_name: call.tool_name.clone(),
                arguments_ref: call.arguments_ref.clone(),
                workflow_tool,
                promise_control: None,
                remote_mcp,
            }
        })
        .collect::<Vec<_>>();
    Ok(ToolInvocationBatchRequest {
        session_id: session_id.clone(),
        run_id,
        turn_id,
        batch_id,
        promise_id_base,
        vfs_working_directory: state
            .lifecycle
            .config
            .as_ref()
            .and_then(|config| config.features.vfs.as_ref())
            .and_then(|vfs| vfs.working_directory.clone()),
        workspace_attachments: state
            .lifecycle
            .config
            .as_ref()
            .and_then(|config| config.features.vfs.as_ref())
            .map(|vfs| vfs.workspaces.clone())
            .unwrap_or_default(),
        active_environment_id: state.environment.active_environment_id.clone(),
        environment_policy: state
            .lifecycle
            .config
            .as_ref()
            .and_then(|config| config.features.environments.clone()),
        subagents_policy: state
            .lifecycle
            .config
            .as_ref()
            .and_then(|config| config.features.subagents.clone()),
        code_mode_policy: state
            .lifecycle
            .config
            .as_ref()
            .and_then(|config| config.features.code_mode.clone()),
        calls,
    })
}

pub fn attach_promise_control_runtime(
    state: &CoreAgentState,
    mut request: ToolInvocationBatchRequest,
    facts: crate::PromiseControlArgumentFacts,
) -> Result<ToolInvocationBatchRequest, DomainError> {
    let expected = request.promise_control_argument_request().ok_or_else(|| {
        DomainError::InvariantViolation(
            "promise-control argument facts supplied for a batch without control calls".to_owned(),
        )
    })?;
    if facts.version != crate::PromiseControlArgumentFacts::VERSION {
        return Err(DomainError::InvariantViolation(format!(
            "unsupported promise-control argument facts version {}",
            facts.version
        )));
    }
    if facts.calls.len() != expected.calls.len() {
        return Err(DomainError::InvariantViolation(format!(
            "promise-control argument facts contain {} calls, expected {}",
            facts.calls.len(),
            expected.calls.len()
        )));
    }

    for (expected_call, call_facts) in expected.calls.iter().zip(&facts.calls) {
        if call_facts.call_id() != &expected_call.call_id {
            return Err(DomainError::InvariantViolation(format!(
                "promise-control argument facts call {} does not match expected call {}",
                call_facts.call_id(),
                expected_call.call_id
            )));
        }
        let call = request
            .calls
            .iter_mut()
            .find(|call| call.call_id == expected_call.call_id)
            .expect("expected promise-control call came from this request");
        if call.promise_control.is_some() {
            return Err(DomainError::InvariantViolation(format!(
                "promise-control runtime facts already attached to call {}",
                call.call_id
            )));
        }
        let crate::PromiseControlArgumentCallFacts::Parsed { promise_ids, .. } = call_facts else {
            continue;
        };
        if promise_ids.is_empty() || promise_ids.len() > 32 {
            return Err(DomainError::InvariantViolation(format!(
                "promise-control call {} has an invalid bounded id count {}",
                call.call_id,
                promise_ids.len()
            )));
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut controls = Vec::with_capacity(promise_ids.len());
        for promise_id in promise_ids {
            if !seen.insert(promise_id) {
                return Err(DomainError::InvariantViolation(format!(
                    "promise-control call {} contains duplicate promise {}",
                    call.call_id, promise_id
                )));
            }
            let projected = match state.promises.promises.get(promise_id) {
                Some(promise) => crate::PromiseControlStateRuntime::Known {
                    ownership: promise.ownership,
                    scope: promise.scope.clone(),
                    promise_status: promise.status,
                },
                None => crate::PromiseControlStateRuntime::Unknown,
            };
            controls.push(crate::PromiseControlRuntime {
                promise_id: promise_id.clone(),
                state: projected,
            });
        }
        call.promise_control = Some(crate::PromiseControlCallRuntime::v1(controls));
    }
    Ok(request)
}

pub fn tool_batch_parked_proposals(
    session_id: &SessionId,
    state: &CoreAgentState,
    batch_id: ToolBatchId,
    call_id: ToolCallId,
    completed_results: Vec<ToolInvocationResult>,
    spec: AwaitSpec,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    let active_run = state
        .runs
        .active
        .as_ref()
        .ok_or_else(|| DomainError::InvariantViolation("no active run".into()))?;
    if active_run.active_tool_batch_id != Some(batch_id) {
        return Err(DomainError::InvariantViolation(
            "parked tool batch does not match active tool batch".into(),
        ));
    }
    let batch = active_run.tool_batches.get(&batch_id).ok_or_else(|| {
        DomainError::InvariantViolation(format!("tool batch {} is missing", batch_id))
    })?;
    if active_run.parked_tool_batch.is_some() {
        return Err(DomainError::InvariantViolation(format!(
            "tool batch {} is already parked",
            batch_id
        )));
    }
    let completed_result = ToolInvocationBatchResult {
        run_id: batch.run_id,
        turn_id: batch.turn_id,
        batch_id: batch.batch_id,
        results: completed_results,
    };
    validate_tool_batch_result(&completed_result)?;
    validate_result_matches_active_tool_batch(state, &completed_result, false)?;
    let completed_call_ids = completed_result
        .results
        .iter()
        .map(|result| result.call_id.clone())
        .collect::<BTreeSet<_>>();
    if !batch.calls.iter().any(|call_state| {
        call_state.status == ToolCallStatus::Pending
            && !completed_call_ids.contains(&call_state.call.call_id)
    }) {
        return Err(DomainError::InvariantViolation(
            "tool batch deferral requires at least one pending call".into(),
        ));
    }
    if batch
        .calls
        .iter()
        .any(|call_state| call_state.status == ToolCallStatus::Accepted)
    {
        return Err(DomainError::InvariantViolation(
            "tool batch deferral requires all invocable calls to be pending".into(),
        ));
    }
    let pending_await_call_ids = batch
        .calls
        .iter()
        .filter(|call_state| {
            call_state.status == ToolCallStatus::Pending
                && call_state
                    .call
                    .tool_id()
                    .is_some_and(|id| id.as_str() == AWAIT_TOOL_ID)
        })
        .map(|call_state| call_state.call.call_id.clone())
        .collect::<Vec<_>>();
    let mut joined_call_ids = BTreeSet::new();
    for result_item in &completed_result.results {
        for effect in &result_item.effects {
            let Some(invocation) =
                crate::core::components::workflow_tool::invocation_from_invoke_effect(effect)?
            else {
                continue;
            };
            if state
                .workflow_tools
                .bindings
                .get(&invocation.workflow_tool_id)
                .is_some_and(|binding| {
                    matches!(
                        binding.completion,
                        crate::WorkflowToolCompletion::Joined { .. }
                    )
                })
            {
                joined_call_ids.insert(result_item.call_id.clone());
            }
        }
    }
    if !joined_call_ids.is_empty() && !pending_await_call_ids.is_empty() {
        let mut results = completed_result
            .results
            .into_iter()
            .map(|result| {
                if joined_call_ids.contains(&result.call_id) {
                    rejected_tool_result(result.call_id, crate::await_batch_conflict_ref())
                } else {
                    result
                }
            })
            .collect::<Vec<_>>();
        for await_call_id in pending_await_call_ids {
            results.push(rejected_tool_result(
                await_call_id,
                crate::await_batch_conflict_ref(),
            ));
        }
        return tool_batch_result_proposals(
            session_id,
            state,
            ToolInvocationBatchResult {
                run_id: batch.run_id,
                turn_id: batch.turn_id,
                batch_id: batch.batch_id,
                results,
            },
        );
    }
    if pending_await_call_ids.len() > 1 {
        let mut results = completed_result.results;
        for call_id in pending_await_call_ids {
            results.push(rejected_tool_result(
                call_id,
                crate::await_batch_conflict_ref(),
            ));
        }
        return tool_batch_result_proposals(
            session_id,
            state,
            ToolInvocationBatchResult {
                run_id: batch.run_id,
                turn_id: batch.turn_id,
                batch_id: batch.batch_id,
                results,
            },
        );
    }
    let await_call_is_pending = batch.calls.iter().any(|call_state| {
        call_state.call.call_id == call_id && call_state.status == ToolCallStatus::Pending
    });
    if !await_call_is_pending {
        return Err(DomainError::InvariantViolation(format!(
            "await deferral references non-pending call {}",
            call_id
        )));
    }
    if !batch.calls.iter().any(|call_state| {
        call_state.call.call_id == call_id
            && call_state
                .call
                .tool_id()
                .is_some_and(|id| id.as_str() == AWAIT_TOOL_ID)
    }) {
        return Err(DomainError::InvariantViolation(format!(
            "parked call {} is not an await call",
            call_id
        )));
    }
    if validate_await_spec_for_active_run(state, active_run.run_id, &spec).is_err() {
        let mut results = completed_result.results;
        results.push(rejected_tool_result(call_id, crate::await_rejected_ref()));
        return tool_batch_result_proposals(
            session_id,
            state,
            ToolInvocationBatchResult {
                run_id: batch.run_id,
                turn_id: batch.turn_id,
                batch_id: batch.batch_id,
                results,
            },
        );
    }
    let joins = CoreAgentJoins {
        run_id: Some(batch.run_id),
        turn_id: Some(batch.turn_id),
        tool_batch_id: Some(batch.batch_id),
        ..CoreAgentJoins::default()
    };
    let mut proposals = tool_call_completed_proposals(state, Some(session_id), completed_result)?;
    proposals.push(CoreAgentEventProposal::new(
        joins,
        CoreAgentEvent::Tool(ToolEvent::BatchParked {
            run_id: batch.run_id,
            turn_id: batch.turn_id,
            batch_id: batch.batch_id,
            suspension: ToolBatchSuspension::AwaitTool { call_id, spec },
        }),
    ));
    Ok(proposals)
}

fn tool_batch_result_proposals(
    session_id: &SessionId,
    state: &CoreAgentState,
    result: ToolInvocationBatchResult,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    validate_tool_batch_result(&result)?;
    validate_result_matches_active_tool_batch(state, &result, false)?;
    tool_call_completed_proposals(state, Some(session_id), result)
}

/// Why an unpark claim no longer holds, when it names the parked batch. Events can
/// overtake a claim while the host prepares its output, and the host then claims
/// again from the state they left. Nothing else about an unpark passes on a later
/// attempt: [`unpark_tool_batch_proposals`] refuses that for good.
pub(crate) fn overtaken_unpark_claim(
    state: &CoreAgentState,
    command: &UnparkToolBatchCommand,
    observed_at_ms: u64,
) -> Option<String> {
    let active_run = state.runs.active.as_ref()?;
    let parked = active_run.parked_tool_batch.as_ref()?;
    if active_run.run_id != command.run_id || parked.batch_id != command.batch_id {
        return None;
    }
    if state.code_tools.scopes.values().any(|scope| {
        crate::code_tool_parent(state, &scope.spec).is_ok_and(|parent| {
            parent.run_id == command.run_id && parent.tool_batch_id == command.batch_id
        }) && scope.calls.values().any(|call| !call.status.is_terminal())
    }) {
        return Some(
            "outer tool batch cannot unpark before its code tool calls are reconciled".to_owned(),
        );
    }
    if command.claim_observed_at_ms > observed_at_ms {
        return Some("tool batch unpark claim is observed in the future".to_owned());
    }
    match await_wake(state, command.claim_observed_at_ms) {
        None => Some("tool batch unpark claim has no satisfied wake".to_owned()),
        Some(actual) if actual != command.claim => Some(format!(
            "tool batch unpark claim {:?} does not match current wake {:?}",
            command.claim, actual
        )),
        Some(_) => None,
    }
}

pub fn unpark_tool_batch_proposals(
    state: &CoreAgentState,
    command: UnparkToolBatchCommand,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    let Some(active_run) = state.runs.active.as_ref() else {
        return Ok(Vec::new());
    };
    if active_run.run_id != command.run_id {
        return Ok(Vec::new());
    }
    let Some(parked) = active_run.parked_tool_batch.as_ref() else {
        return Ok(Vec::new());
    };
    if parked.batch_id != command.batch_id {
        return Ok(Vec::new());
    }
    let result = match (&parked.suspension, command.output) {
        (
            ToolBatchSuspension::AwaitTool { .. },
            ToolBatchUnparkOutput::AwaitTool {
                result_ref,
                additional_context,
                attachments,
            },
        ) => await_unpark_result(state, result_ref, additional_context, attachments)?,
        (
            ToolBatchSuspension::JoinedWorkflowCalls { .. },
            ToolBatchUnparkOutput::JoinedWorkflowCalls { additional_context },
        ) => joined_workflow_unpark_result(
            state,
            command.claim == AwaitOutcome::Cancelled,
            &additional_context,
        )?,
        _ => {
            return Err(DomainError::InvariantViolation(
                "tool batch unpark output does not match the parked suspension".to_owned(),
            ));
        }
    };
    validate_tool_batch_result(&result)?;
    validate_result_matches_active_tool_batch(state, &result, true)?;
    let joins = CoreAgentJoins {
        run_id: Some(result.run_id),
        turn_id: Some(result.turn_id),
        tool_batch_id: Some(result.batch_id),
        ..CoreAgentJoins::default()
    };
    let mut proposals = Vec::new();
    if command.claim == AwaitOutcome::Cancelled
        && let ToolBatchSuspension::JoinedWorkflowCalls { calls, .. } = &parked.suspension
    {
        for joined in calls {
            if state
                .promises
                .promises
                .get(&joined.promise_id)
                .is_some_and(|promise| promise.status == PromiseStatus::Pending)
            {
                proposals.push(CoreAgentEventProposal::new(
                    joins.clone(),
                    CoreAgentEvent::Promise(PromiseEvent::Cancelled {
                        promise_id: joined.promise_id.clone(),
                    }),
                ));
            }
        }
    }
    proposals.push(CoreAgentEventProposal::new(
        joins.clone(),
        CoreAgentEvent::Tool(ToolEvent::BatchUnparked {
            run_id: result.run_id,
            turn_id: result.turn_id,
            batch_id: result.batch_id,
        }),
    ));
    proposals.extend(tool_call_completed_proposals(state, None, result)?);
    Ok(proposals)
}

pub fn await_wake(state: &CoreAgentState, now_ms: u64) -> Option<AwaitOutcome> {
    let active_run = state.runs.active.as_ref()?;
    let parked = active_run.parked_tool_batch.as_ref()?;
    if active_run.status == crate::RunStatus::Cancelling {
        return Some(AwaitOutcome::Cancelled);
    }
    let spec = parked.suspension.spec();
    if spec
        .deadline_at_ms
        .is_some_and(|deadline| deadline <= now_ms)
    {
        return Some(AwaitOutcome::Timeout);
    }
    if spec.promise_ids.is_empty() {
        return None;
    }
    let terminal = parked
        .suspension
        .spec()
        .promise_ids
        .iter()
        .filter_map(|promise_id| state.promises.promises.get(promise_id))
        .filter(|promise| promise.status.is_terminal())
        .count();
    match spec.mode {
        AwaitMode::All if terminal == spec.promise_ids.len() => Some(AwaitOutcome::Terminal),
        AwaitMode::Any if terminal >= 1 => Some(AwaitOutcome::Terminal),
        // A ready result wins the race. Either way the next turn consumes
        // steering, so this batch of input cannot interrupt a later await.
        _ if matches!(parked.suspension, ToolBatchSuspension::AwaitTool { .. })
            && crate::core::components::run::has_unconsumed_steering(active_run)
            && active_run.open_interactions().next().is_none() =>
        {
            Some(AwaitOutcome::Interrupted)
        }
        _ => None,
    }
}

pub(crate) fn validate_await_spec_for_active_run(
    state: &CoreAgentState,
    run_id: crate::RunId,
    spec: &AwaitSpec,
) -> Result<(), DomainError> {
    if spec.promise_ids.is_empty() {
        return Err(DomainError::InvariantViolation(
            "await requires at least one promise id".to_owned(),
        ));
    }
    for promise_id in &spec.promise_ids {
        let Some(promise) = state.promises.promises.get(promise_id) else {
            return Err(DomainError::InvariantViolation(format!(
                "unknown promise {}",
                promise_id
            )));
        };
        if promise.ownership != PromiseOwnership::Model {
            return Err(DomainError::InvariantViolation(format!(
                "promise {} is runtime-owned and cannot be awaited by the model",
                promise_id
            )));
        }
        match promise.scope {
            crate::PromiseScope::Run {
                run_id: promise_run_id,
            } if promise_run_id != run_id => {
                return Err(DomainError::InvariantViolation(format!(
                    "promise {} is scoped to run {}, not run {}",
                    promise_id, promise_run_id, run_id
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Supplemental entries ride beside a tool result; they may only be
/// user-role messages, never results or calls of their own.
fn validate_supplemental_entries(
    entries: &[ContextEntryInput],
    what: &dyn std::fmt::Display,
) -> Result<(), DomainError> {
    for entry in entries {
        if !matches!(
            entry.kind,
            ContextEntryKind::Message {
                role: ContextMessageRole::User
            }
        ) {
            return Err(DomainError::InvariantViolation(format!(
                "{what} supplemental entries must be user messages, got {:?}",
                entry.kind
            )));
        }
    }
    Ok(())
}

fn await_unpark_result(
    state: &CoreAgentState,
    result_ref: BlobRef,
    additional_context: Vec<ContextEntryInput>,
    attachments: Vec<crate::Attachment>,
) -> Result<ToolInvocationBatchResult, DomainError> {
    validate_supplemental_entries(&additional_context, &"await")?;
    let active_run = state
        .runs
        .active
        .as_ref()
        .ok_or_else(|| DomainError::InvariantViolation("no active run".into()))?;
    let parked = active_run.parked_tool_batch.as_ref().ok_or_else(|| {
        DomainError::InvariantViolation("await unpark requires a parked tool batch".to_owned())
    })?;
    let ToolBatchSuspension::AwaitTool { call_id, .. } = &parked.suspension else {
        return Err(DomainError::InvariantViolation(
            "await unpark requires an await-tool suspension".to_owned(),
        ));
    };
    let batch = active_run
        .tool_batches
        .get(&parked.batch_id)
        .ok_or_else(|| {
            DomainError::InvariantViolation(format!("tool batch {} is missing", parked.batch_id))
        })?;
    // The combined await result first, then whatever the awaited results
    // supplied, in the order the runtime prepared it.
    let mut model_visible_context_entries = vec![ToolInvocationResult::tool_result_context_entry(
        call_id,
        ToolCallStatus::Succeeded,
        result_ref.clone(),
    )];
    model_visible_context_entries.extend(additional_context);
    Ok(ToolInvocationBatchResult {
        run_id: active_run.run_id,
        turn_id: batch.turn_id,
        batch_id: batch.batch_id,
        results: vec![ToolInvocationResult {
            effects: Vec::new(),
            duration_ms: None,
            output_bytes: None,
            truncated: false,
            call_id: call_id.clone(),
            status: ToolCallStatus::Succeeded,
            output_ref: Some(result_ref),
            model_visible_context_entries,
            error_ref: None,
            attachments,
        }],
    })
}

fn joined_workflow_unpark_result(
    state: &CoreAgentState,
    cancel_pending: bool,
    additional_context: &[crate::PromiseContextEntries],
) -> Result<ToolInvocationBatchResult, DomainError> {
    let active_run = state
        .runs
        .active
        .as_ref()
        .ok_or_else(|| DomainError::InvariantViolation("no active run".into()))?;
    let parked = active_run.parked_tool_batch.as_ref().ok_or_else(|| {
        DomainError::InvariantViolation("joined unpark requires a parked tool batch".to_owned())
    })?;
    let ToolBatchSuspension::JoinedWorkflowCalls { calls, .. } = &parked.suspension else {
        return Err(DomainError::InvariantViolation(
            "joined unpark requires a joined-workflow suspension".to_owned(),
        ));
    };
    let batch = active_run
        .tool_batches
        .get(&parked.batch_id)
        .ok_or_else(|| {
            DomainError::InvariantViolation(format!("tool batch {} is missing", parked.batch_id))
        })?;
    for supplement in additional_context {
        if !calls
            .iter()
            .any(|joined| joined.promise_id == supplement.promise_id)
        {
            return Err(DomainError::InvariantViolation(format!(
                "supplemental entries name promise {}, which no joined call of this batch owns",
                supplement.promise_id
            )));
        }
        validate_supplemental_entries(&supplement.entries, &supplement.promise_id)?;
    }
    let mut results = Vec::with_capacity(calls.len());
    for joined in calls {
        let promise = state
            .promises
            .promises
            .get(&joined.promise_id)
            .ok_or_else(|| {
                DomainError::InvariantViolation(format!(
                    "joined Promise {} is missing",
                    joined.promise_id
                ))
            })?;
        if promise.ownership != PromiseOwnership::Runtime
            || (!promise.status.is_terminal() && !cancel_pending)
        {
            return Err(DomainError::InvariantViolation(format!(
                "joined Promise {} is not a terminal runtime-owned Promise",
                joined.promise_id
            )));
        }
        let crate::core::components::promise::JoinedCallOutcome {
            status,
            output_ref,
            error_ref,
            content_ref,
        } = crate::core::components::promise::joined_call_outcome(promise, cancel_pending)
            .expect("terminality was checked above");
        let mut model_visible_context_entries =
            vec![ToolInvocationResult::tool_result_context_entry(
                &joined.call_id,
                status,
                content_ref,
            )];
        let mut attachments = Vec::new();
        if status == ToolCallStatus::Succeeded {
            model_visible_context_entries.extend(
                additional_context
                    .iter()
                    .filter(|item| item.promise_id == joined.promise_id)
                    .flat_map(|item| item.entries.iter().cloned()),
            );
            attachments.extend(
                additional_context
                    .iter()
                    .filter(|item| item.promise_id == joined.promise_id)
                    .flat_map(|item| item.attachments.iter().cloned()),
            );
        }
        results.push(ToolInvocationResult {
            effects: Vec::new(),
            duration_ms: None,
            output_bytes: None,
            truncated: false,
            call_id: joined.call_id.clone(),
            status,
            output_ref,
            model_visible_context_entries,
            error_ref,
            attachments,
        });
    }
    Ok(ToolInvocationBatchResult {
        run_id: active_run.run_id,
        turn_id: batch.turn_id,
        batch_id: batch.batch_id,
        results,
    })
}

/// A tool result may only mint promise ids from its batch's slot: at or
/// above the base recorded when the batch was created, and never one the
/// session already holds. Executors number from
/// `ToolInvocationBatchRequest::promise_id_base`; this is the half of that
/// contract checked while proposals are built, before anything is appended.
fn validate_minted_promise_id(
    state: &CoreAgentState,
    run_id: crate::RunId,
    batch_id: crate::ToolBatchId,
    promise_id: &crate::PromiseId,
    origin: Option<&crate::CodeToolOrigin>,
    minted_in_result: &mut BTreeSet<crate::PromiseId>,
) -> Result<(), DomainError> {
    let base = if let Some(origin) = origin {
        let call = crate::code_tool_call(state, origin).ok_or_else(|| {
            DomainError::InvariantViolation("unknown code tool promise reservation".to_owned())
        })?;
        if promise_id
            .number()
            .checked_sub(call.promise_id_base)
            .is_some_and(|offset| offset >= crate::CODE_TOOL_PROMISE_SLOTS)
        {
            return Err(DomainError::InvariantViolation(
                "code tool effect exceeded its reserved promise ids".to_owned(),
            ));
        }
        call.promise_id_base
    } else {
        state
            .runs
            .active
            .as_ref()
            .filter(|active| active.run_id == run_id)
            .and_then(|active| active.tool_batches.get(&batch_id))
            .map(|batch| batch.promise_id_base)
            .ok_or_else(|| {
                DomainError::InvariantViolation(format!(
                    "tool batch {batch_id} of run {run_id} is not active"
                ))
            })?
    };
    if promise_id.number() < base {
        return Err(DomainError::InvariantViolation(format!(
            "promise {promise_id} was minted below tool batch {batch_id}'s promise base {base}"
        )));
    }
    if state.promises.promises.contains_key(promise_id)
        || !minted_in_result.insert(promise_id.clone())
    {
        return Err(DomainError::InvariantViolation(format!(
            "promise {promise_id} already exists"
        )));
    }
    Ok(())
}

/// A call the harness answers itself, with a well-known error, because the batch
/// it arrived in cannot proceed.
fn rejected_tool_result(call_id: ToolCallId, error_ref: BlobRef) -> ToolInvocationResult {
    ToolInvocationResult {
        attachments: Vec::new(),
        duration_ms: None,
        output_bytes: None,
        truncated: false,
        call_id: call_id.clone(),
        status: ToolCallStatus::Failed,
        output_ref: None,
        model_visible_context_entries: vec![ToolInvocationResult::tool_result_context_entry(
            &call_id,
            ToolCallStatus::Failed,
            error_ref.clone(),
        )],
        error_ref: Some(error_ref),
        effects: Vec::new(),
    }
}

/// A question a call raises becomes a non-blocking interaction of its run, in the
/// same append as the call. When the session already holds as many open
/// interactions as it may, the call fails instead, so the model learns why.
fn raise_interaction_from_result(
    state: &CoreAgentState,
    result_item: &mut ToolInvocationResult,
    run_id: crate::RunId,
    joins: &CoreAgentJoins,
    raised: &mut u64,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    let mut questions = Vec::new();
    for effect in &result_item.effects {
        if let Some(question) =
            crate::core::components::interaction::interaction_request_from_effect(effect)?
        {
            questions.push(question);
        }
    }
    let Some((message, fields)) = questions.pop() else {
        return Ok(Vec::new());
    };
    if !questions.is_empty() {
        return Err(DomainError::InvariantViolation(format!(
            "tool call {} raised more than one interaction",
            result_item.call_id
        )));
    }
    if result_item.status != ToolCallStatus::Succeeded {
        return Err(DomainError::InvariantViolation(format!(
            "failed tool call {} raised an interaction",
            result_item.call_id
        )));
    }
    let open = u64::try_from(state.interactions.len()).unwrap_or(u64::MAX);
    if open.saturating_add(*raised) >= crate::MAX_OPEN_INTERACTIONS as u64 {
        *result_item =
            rejected_tool_result(result_item.call_id.clone(), crate::interaction_limit_ref());
        return Ok(Vec::new());
    }
    *raised += 1;
    let number = state
        .id_cursors
        .last_interaction_id
        .checked_add(*raised)
        .ok_or_else(|| DomainError::InvariantViolation("interaction id cursor exhausted".into()))?;
    Ok(vec![CoreAgentEventProposal::new(
        joins.clone(),
        CoreAgentEvent::Interaction(InteractionEvent::Requested {
            interaction: crate::InteractionRequest {
                interaction_id: InteractionId::new(format!("interaction_{number}")),
                run_id,
                kind: crate::InteractionKind::Input,
                subject: crate::InteractionSubject::Question { message },
                fields,
                continuation: crate::InteractionContinuation::Input,
            },
        }),
    )])
}

fn tool_call_completed_proposals(
    state: &CoreAgentState,
    session_id: Option<&SessionId>,
    result: ToolInvocationBatchResult,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    tool_call_completed_proposals_inner(state, session_id, result, None)
}

pub(crate) fn code_tool_result_proposals(
    state: &CoreAgentState,
    session_id: &SessionId,
    origin: crate::CodeToolOrigin,
    result: ToolInvocationBatchResult,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    validate_tool_batch_result(&result)?;
    tool_call_completed_proposals_inner(state, Some(session_id), result, Some(origin))
}

fn tool_call_completed_proposals_inner(
    state: &CoreAgentState,
    session_id: Option<&SessionId>,
    result: ToolInvocationBatchResult,
    origin: Option<crate::CodeToolOrigin>,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    let mut proposals = Vec::new();
    let mut cancelled_in_result = BTreeSet::new();
    let mut minted_promises = BTreeSet::new();
    let mut pending_workflow_tool_invocations = BTreeMap::<crate::WorkflowToolId, u32>::new();
    let mut joined_calls = Vec::new();
    let mut joined_promise_proposals = Vec::new();
    let mut joined_tool_proposals = Vec::new();
    let mut raised_interactions = 0_u64;
    let mut saw_environment_selection_effect = false;
    for mut result_item in result.results {
        let call_id = result_item.call_id.clone();
        let joins = CoreAgentJoins {
            run_id: Some(result.run_id),
            turn_id: Some(result.turn_id),
            tool_batch_id: Some(result.batch_id),
            tool_call_id: Some(call_id.clone()),
            ..CoreAgentJoins::default()
        };
        let interaction_proposals = raise_interaction_from_result(
            state,
            &mut result_item,
            result.run_id,
            &joins,
            &mut raised_interactions,
        )?;
        // Promise creations ride tool effects: each becomes an explicit
        // log event in the same append as the call completion, so promise
        // state is rebuilt from the log like everything else.
        let mut promise_proposals = Vec::new();
        let mut tool_proposals = Vec::new();
        let mut environment_proposals = Vec::new();
        let mut saw_workflow_tool_effect = false;
        for effect in &result_item.effects {
            if let Some(event) =
                crate::core::components::environment::environment_event_from_effect(effect)?
            {
                // A sibling call completed earlier (per-call resumes) may
                // already have selected an environment; the exclusivity
                // invariant spans the whole batch, not one result set.
                if saw_environment_selection_effect
                    || (origin.is_none()
                        && batch_has_terminal_environment_selection(state, result.batch_id))
                {
                    return Err(DomainError::InvariantViolation(
                        "tool batch produced more than one environment selection effect".to_owned(),
                    ));
                }
                if result_item.status != ToolCallStatus::Succeeded {
                    return Err(DomainError::InvariantViolation(format!(
                        "failed tool call {} produced an environment selection effect",
                        call_id
                    )));
                }
                if state
                    .lifecycle
                    .config
                    .as_ref()
                    .and_then(|config| config.features.environments.as_ref())
                    .is_none()
                {
                    return Err(DomainError::InvariantViolation(
                        "environment selection effect requires the environments feature".to_owned(),
                    ));
                }
                saw_environment_selection_effect = true;
                environment_proposals.push(CoreAgentEventProposal::new(
                    joins.clone(),
                    CoreAgentEvent::Environment(event),
                ));
            }
            if let Some(promise) =
                crate::core::components::promise::promise_from_create_effect(effect, result.run_id)?
            {
                validate_minted_promise_id(
                    state,
                    result.run_id,
                    result.batch_id,
                    &promise.promise_id,
                    origin.as_ref(),
                    &mut minted_promises,
                )?;
                promise_proposals.push(CoreAgentEventProposal::new(
                    joins.clone(),
                    CoreAgentEvent::Promise(PromiseEvent::Created { promise }),
                ));
            }
            if let Some(promise_id) =
                crate::core::components::promise::promise_id_from_cancel_effect(effect)?
            {
                let Some(promise) = state.promises.promises.get(&promise_id) else {
                    if crate::core::components::promise::promise_was_pruned(state, &promise_id) {
                        continue;
                    }
                    return Err(DomainError::InvariantViolation(format!(
                        "promise cancel effect references unknown promise {}",
                        promise_id
                    )));
                };
                if promise.ownership != PromiseOwnership::Model {
                    return Err(DomainError::InvariantViolation(format!(
                        "promise {} is runtime-owned and cannot be cancelled by the model",
                        promise_id
                    )));
                }
                if promise.status.is_terminal() || !cancelled_in_result.insert(promise_id.clone()) {
                    continue;
                }
                promise_proposals.push(CoreAgentEventProposal::new(
                    joins.clone(),
                    CoreAgentEvent::Promise(PromiseEvent::Cancelled { promise_id }),
                ));
            }
            if let Some(promise_id) =
                crate::core::components::promise::promise_id_from_detach_effect(effect)?
            {
                let Some(promise) = state.promises.promises.get(&promise_id) else {
                    if crate::core::components::promise::promise_was_pruned(state, &promise_id) {
                        continue;
                    }
                    return Err(DomainError::InvariantViolation(format!(
                        "promise detach effect references unknown promise {}",
                        promise_id
                    )));
                };
                if promise.ownership != PromiseOwnership::Model {
                    return Err(DomainError::InvariantViolation(format!(
                        "promise {} is runtime-owned and cannot be detached by the model",
                        promise_id
                    )));
                }
                // A cancel earlier in this result is not yet in `state`, and the
                // reducer refuses to detach a promise it has just cancelled.
                if promise.status.is_terminal() || cancelled_in_result.contains(&promise_id) {
                    continue;
                }
                match promise.scope {
                    crate::PromiseScope::Session => continue,
                    crate::PromiseScope::Run { run_id } if run_id == result.run_id => {}
                    crate::PromiseScope::Run { run_id } => {
                        return Err(DomainError::InvariantViolation(format!(
                            "promise detach effect references promise {} scoped to run {}, not result run {}",
                            promise_id, run_id, result.run_id
                        )));
                    }
                }
                promise_proposals.push(CoreAgentEventProposal::new(
                    joins.clone(),
                    CoreAgentEvent::Promise(PromiseEvent::Detached { promise_id }),
                ));
            }
            if let Some(invocation) =
                crate::core::components::workflow_tool::invocation_from_invoke_effect(effect)?
            {
                if saw_workflow_tool_effect {
                    return Err(DomainError::InvariantViolation(format!(
                        "tool call {} produced more than one workflow tool invoke effect",
                        call_id
                    )));
                }
                saw_workflow_tool_effect = true;
                if result_item.status != ToolCallStatus::Succeeded {
                    return Err(DomainError::InvariantViolation(format!(
                        "failed tool call {} produced a workflow tool invoke effect",
                        call_id
                    )));
                }
                let session_id = session_id.ok_or_else(|| {
                    DomainError::InvariantViolation(
                        "workflow tool invoke effect was admitted without session identity"
                            .to_owned(),
                    )
                })?;
                let pending = pending_workflow_tool_invocations
                    .get(&invocation.workflow_tool_id)
                    .copied()
                    .unwrap_or(0);
                crate::core::components::workflow_tool::validate_invoke_effect(
                    state,
                    session_id,
                    result.run_id,
                    result.turn_id,
                    result.batch_id,
                    &call_id,
                    &invocation,
                    pending,
                )?;
                pending_workflow_tool_invocations.insert(
                    invocation.workflow_tool_id.clone(),
                    pending.saturating_add(1),
                );
                let binding = state
                    .workflow_tools
                    .bindings
                    .get(&invocation.workflow_tool_id)
                    .expect("binding was validated by validate_invoke_effect");
                let is_joined = matches!(
                    binding.completion,
                    crate::WorkflowToolCompletion::Joined { .. }
                );
                if is_joined && result_item.effects.len() != 1 {
                    return Err(DomainError::InvariantViolation(
                        "joined workflow tool result must contain only its invoke effect"
                            .to_owned(),
                    ));
                }
                // Keyed completion promises are created atomically with the
                // invocation, before its Invoked fact, with the canonical
                // producer-authorized source.
                if let Some(promises) = &invocation.completion_promises {
                    let deadline_at_ms =
                        crate::core::components::workflow_tool::completion_deadline_from_invoke_effect(
                            effect,
                        )?;
                    if let crate::WorkflowToolCompletion::Joined {
                        deadline_after_ms, ..
                    } = &binding.completion
                        && (deadline_after_ms.is_some() != deadline_at_ms.is_some()
                            || deadline_at_ms == Some(0))
                    {
                        return Err(DomainError::InvariantViolation(
                            "joined workflow tool invocation does not carry the hard completion deadline its binding declares"
                                .to_owned(),
                        ));
                    }
                    for (key, promise_id) in promises {
                        validate_minted_promise_id(
                            state,
                            result.run_id,
                            result.batch_id,
                            promise_id,
                            origin.as_ref(),
                            &mut minted_promises,
                        )?;
                        let source =
                            crate::core::components::workflow_tool::completion_promise_source(
                                binding,
                                &invocation,
                                key,
                            )?;
                        promise_proposals.push(CoreAgentEventProposal::new(
                            joins.clone(),
                            CoreAgentEvent::Promise(PromiseEvent::Created {
                                promise: crate::Promise {
                                    promise_id: promise_id.clone(),
                                    source,
                                    scope: crate::PromiseScope::Run {
                                        run_id: result.run_id,
                                    },
                                    ownership: if is_joined {
                                        PromiseOwnership::Runtime
                                    } else {
                                        PromiseOwnership::Model
                                    },
                                    status: PromiseStatus::Pending,
                                    payload_ref: None,
                                    error_ref: None,
                                    deadline_at_ms,
                                },
                            }),
                        ));
                    }
                }
                // The trusted effect is one carrier; the durable event
                // family follows the binding's target lifecycle.
                if is_joined {
                    let promise_id = invocation
                        .completion_promises
                        .as_ref()
                        .and_then(|promises| promises.get(crate::REPLY_COMPLETION_KEY))
                        .cloned()
                        .expect("Joined invocation validation requires one reply Promise");
                    joined_calls.push(crate::JoinedWorkflowCall {
                        call_id: call_id.clone(),
                        invocation_id: invocation.invocation_id.clone(),
                        promise_id,
                    });
                }
                let event = match &binding.target {
                    crate::WorkflowToolTarget::Start { start } => {
                        let execution_id = crate::workflow_tool_execution_id(
                            &invocation.invocation_id,
                            &start.recipe_fingerprint,
                        );
                        crate::WorkflowToolEvent::StartRequested {
                            invocation,
                            execution_id,
                        }
                    }
                    crate::WorkflowToolTarget::Bound { .. } => {
                        crate::WorkflowToolEvent::Invoked { invocation }
                    }
                };
                tool_proposals.push(CoreAgentEventProposal::new(
                    joins.clone(),
                    CoreAgentEvent::WorkflowTool(event),
                ));
                if is_joined {
                    joined_promise_proposals.append(&mut promise_proposals);
                    joined_tool_proposals.append(&mut tool_proposals);
                }
            }
        }
        let is_joined_call = joined_calls
            .last()
            .is_some_and(|joined| joined.call_id == call_id);
        if !is_joined_call {
            proposals.push(CoreAgentEventProposal::new(
                joins,
                match &origin {
                    Some(origin) => CoreAgentEvent::CodeTool(crate::CodeToolEvent::CallCompleted {
                        origin: origin.clone(),
                        result: result_item.into(),
                    }),
                    None => CoreAgentEvent::Tool(ToolEvent::CallCompleted {
                        run_id: result.run_id,
                        turn_id: result.turn_id,
                        batch_id: result.batch_id,
                        result: invocation_result_to_call_result(result_item),
                    }),
                },
            ));
            proposals.extend(promise_proposals);
            proposals.extend(tool_proposals);
            proposals.extend(environment_proposals);
            proposals.extend(interaction_proposals);
        } else if !promise_proposals.is_empty()
            || !tool_proposals.is_empty()
            || !environment_proposals.is_empty()
            || !interaction_proposals.is_empty()
        {
            return Err(DomainError::InvariantViolation(
                "joined workflow tool result mixed joined and unrelated effects".to_owned(),
            ));
        }
    }
    if !joined_calls.is_empty() {
        proposals.extend(joined_promise_proposals);
        // A code tool call is one call, as its await deferral says too. A model batch
        // defers as a whole, so it names none.
        let joins = CoreAgentJoins {
            run_id: Some(result.run_id),
            turn_id: Some(result.turn_id),
            tool_batch_id: Some(result.batch_id),
            tool_call_id: origin.as_ref().map(crate::code_tool_call_id),
            ..CoreAgentJoins::default()
        };
        let promise_ids = joined_calls
            .iter()
            .map(|call| call.promise_id.clone())
            .collect();
        proposals.push(CoreAgentEventProposal::new(joins, {
            let suspension = ToolBatchSuspension::JoinedWorkflowCalls {
                calls: joined_calls,
                spec: AwaitSpec {
                    promise_ids,
                    mode: AwaitMode::All,
                    deadline_at_ms: None,
                },
            };
            match origin {
                Some(origin) => CoreAgentEvent::CodeTool(crate::CodeToolEvent::CallDeferred {
                    origin,
                    suspension,
                }),
                None => CoreAgentEvent::Tool(ToolEvent::BatchParked {
                    run_id: result.run_id,
                    turn_id: result.turn_id,
                    batch_id: result.batch_id,
                    suspension,
                }),
            }
        }));
        proposals.extend(joined_tool_proposals);
    }
    Ok(proposals)
}

fn batch_has_terminal_environment_selection(state: &CoreAgentState, batch_id: ToolBatchId) -> bool {
    state
        .runs
        .active
        .as_ref()
        .and_then(|active_run| active_run.tool_batches.get(&batch_id))
        .is_some_and(|batch| {
            batch.calls.iter().any(|call_state| {
                call_state.result.as_ref().is_some_and(|result| {
                    result
                        .effects
                        .iter()
                        .any(crate::core::components::environment::is_environment_selection_effect)
                })
            })
        })
}

fn validate_tool_batch_result(result: &ToolInvocationBatchResult) -> Result<(), DomainError> {
    let mut seen = BTreeSet::new();
    for result in &result.results {
        if !seen.insert(result.call_id.clone()) {
            return Err(DomainError::InvariantViolation(format!(
                "duplicate tool invocation result for call {}",
                result.call_id
            )));
        }
        if !matches!(
            result.status,
            ToolCallStatus::Succeeded | ToolCallStatus::Failed | ToolCallStatus::Cancelled
        ) {
            return Err(DomainError::InvariantViolation(
                "tool invocation result must have a terminal call status".into(),
            ));
        }
    }
    Ok(())
}

fn validate_result_matches_active_tool_batch(
    state: &CoreAgentState,
    result: &ToolInvocationBatchResult,
    require_parked: bool,
) -> Result<(), DomainError> {
    let active_run = state
        .runs
        .active
        .as_ref()
        .ok_or_else(|| DomainError::InvariantViolation("no active run".into()))?;
    if active_run.run_id != result.run_id
        || active_run.active_tool_batch_id != Some(result.batch_id)
    {
        return Err(DomainError::InvariantViolation(
            "tool invocation result does not match active tool batch".into(),
        ));
    }
    let batch = active_run
        .tool_batches
        .get(&result.batch_id)
        .ok_or_else(|| {
            DomainError::InvariantViolation(format!("tool batch {} is missing", result.batch_id))
        })?;
    if batch.turn_id != result.turn_id {
        return Err(DomainError::InvariantViolation(
            "tool invocation result does not match active turn".into(),
        ));
    }
    let is_parked = active_run
        .parked_tool_batch
        .as_ref()
        .is_some_and(|parked| parked.batch_id == result.batch_id);
    match (require_parked, is_parked) {
        (true, false) => {
            return Err(DomainError::InvariantViolation(format!(
                "tool batch {} is not parked",
                result.batch_id
            )));
        }
        (false, true) => {
            return Err(DomainError::InvariantViolation(
                "parked tool batch must be unparked by command".into(),
            ));
        }
        _ => {}
    }
    for result_item in &result.results {
        let call_state = batch
            .calls
            .iter()
            .find(|call_state| call_state.call.call_id == result_item.call_id)
            .ok_or_else(|| {
                DomainError::InvariantViolation(format!(
                    "tool invocation result references missing call {}",
                    result_item.call_id
                ))
            })?;
        if call_state.status != ToolCallStatus::Pending {
            return Err(DomainError::InvariantViolation(
                "tool invocation result requires pending tool calls".into(),
            ));
        }
    }
    Ok(())
}

fn invocation_result_to_call_result(result: ToolInvocationResult) -> ToolCallResult {
    ToolCallResult {
        attachments: result.attachments,
        call_id: result.call_id,
        status: result.status,
        output_ref: result.output_ref,
        model_visible_context_entries: result.model_visible_context_entries,
        error_ref: result.error_ref,
        effects: result.effects,
        duration_ms: result.duration_ms,
        output_bytes: result.output_bytes,
        truncated: result.truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BlobRef, CommandRejectionDetails, CommandRejectionKind, CompactionPolicy,
        ContextCompactionStatus, ContextCompactionTrigger, ContextConfig, ContextEntry,
        ContextEntryId, ContextEntryInput, ContextEntryKey, ContextEntryKind, ContextRemovalReason,
        CoreAgentCommand, FunctionToolSpec, LlmGenerationFacts, LlmRequest, ModelSelection,
        OPENAI_RESPONSES_COMPACTION_PROVIDER_KIND, ObservedToolCall, ProviderApiKind, RunConfig,
        RunFailureKind, RunId, RunRequestCommand, RunRequestSource, RunStatus, SessionConfig,
        TokenEstimate, TokenEstimateQuality, ToolBatchOutcome, ToolChoice, ToolEffect, ToolId,
        ToolInvocationResult, ToolKind, ToolName, ToolParallelism, ToolSpec, TurnId,
        WorkflowEndpointRef, WorkflowToolDefinition, WorkflowToolId, WorkflowToolInvocation,
    };

    fn config() -> SessionConfig {
        SessionConfig {
            model: ModelSelection {
                api_kind: ProviderApiKind::OpenAiResponses,
                provider_id: "openai".to_owned(),
                model: "gpt-test".to_owned(),
            },
            generation: Default::default(),
            limits: Default::default(),
            context: ContextConfig {
                input_limit_tokens: None,
                compaction: None,
            },
            features: Default::default(),
        }
    }

    fn run_config() -> RunConfig {
        RunConfig::default()
    }

    fn standalone_compaction_config(
        compact_threshold_tokens: Option<u32>,
        target_tokens: Option<u32>,
    ) -> SessionConfig {
        let mut config = config();
        config.context.compaction = Some(CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens,
            target_tokens,
        });
        config
    }

    fn commit_action(drive: &mut CoreAgentDrive, action: CoreAgentAction) -> Vec<CoreAgentEntry> {
        let CoreAgentAction::AppendEvents {
            expected_head,
            events,
        } = action
        else {
            panic!("expected append action");
        };
        assert_eq!(expected_head, drive.head().cloned());
        let mut head = expected_head;
        let entries = events
            .into_iter()
            .map(|event| {
                let seq = head
                    .as_ref()
                    .map_or(1, |position| position.seq.as_u64() + 1);
                let position = SessionPosition {
                    seq: crate::EventSeq::new(seq),
                };
                head = Some(position.clone());
                StoredSessionEntry {
                    position,
                    observed_at_ms: event.observed_at_ms,
                    joins: event.joins,
                    event: event.event,
                }
            })
            .collect::<Vec<_>>();
        drive.resume_appended(entries).expect("resume appended")
    }

    fn rebuild_llm_request_for_planned_turn(
        entries: &[CoreAgentEntry],
        target_turn_id: TurnId,
    ) -> Result<Option<LlmRequest>, DomainError> {
        let mut state = CoreAgentState::new();
        for entry in entries {
            if let CoreAgentEvent::Turn(TurnEvent::Planned {
                turn_id,
                run_id,
                request_fingerprint,
                config_revision,
                context_revision,
                toolset_revision,
            }) = &entry.event
                && *turn_id == target_turn_id
            {
                let active_run = state.runs.active.as_ref().ok_or_else(|| {
                    DomainError::InvariantViolation(
                        "planned turn reconstruction requires an active run".into(),
                    )
                })?;
                if active_run.run_id != *run_id || active_run.active_turn_id != Some(*turn_id) {
                    return Err(DomainError::InvariantViolation(
                        "planned turn reconstruction run/turn does not match active state".into(),
                    ));
                }
                let planned = crate::PlannedRequestState {
                    request_fingerprint: request_fingerprint.clone(),
                    config_revision: *config_revision,
                    context_revision: *context_revision,
                    toolset_revision: *toolset_revision,
                };
                return crate::core::components::llm::build_planned_llm_request(
                    &state, active_run, *turn_id, &planned,
                )
                .map(Some);
            }
            crate::core::apply::apply_event(&mut state, entry)?;
        }
        Ok(None)
    }

    /// A host can list a session and read its log with a commit between the
    /// two. The drive plans from what it reduced, so its compare-and-swap head is
    /// the state's position however old the listing was.
    #[test]
    fn a_drive_fences_appends_on_the_position_of_its_own_state() {
        let mut writer =
            CoreAgentDrive::from_replayed(SessionId::new("listed"), CoreAgentState::new());
        open_session(&mut writer);
        let listed_head = writer.head().cloned();
        let upsert = writer
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("a.key"),
                    entry: ContextEntryInput {
                        kind: ContextEntryKind::ProviderOpaque,
                        content: crate::ContentRef {
                            content_ref: BlobRef::from_bytes(b"x"),
                            media_type: None,
                            provider_kind: None,
                        },
                        preview: None,
                        origin: None,
                        provenance_ref: None,
                        token_estimate: None,
                    },
                },
                2,
            )
            .expect("admit upsert");
        commit_action(&mut writer, upsert);
        let reduced_to = writer.state().reduced_to.clone();
        assert!(reduced_to.is_some());
        assert_ne!(listed_head, reduced_to);

        let mut reader =
            CoreAgentDrive::from_replayed(SessionId::new("listed"), writer.state().clone());
        assert_eq!(reader.head(), reduced_to.as_ref());
        let CoreAgentAction::AppendEvents { expected_head, .. } = reader
            .admit_command(CoreAgentCommand::CloseSession { force: false }, 3)
            .expect("admit close")
        else {
            panic!("expected an append");
        };
        assert_eq!(expected_head, reduced_to);
    }

    #[test]
    fn input_origin_survives_run_and_steering_replay_and_may_be_absent() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("origin-test"), CoreAgentState::new());
        open_session(&mut drive);
        let checkpoint = drive.state().clone();
        let mut input = user_input(BlobRef::from_bytes(b"hello"));
        input[0].origin = Some("user:operator".into());
        let action = drive
            .admit_command(request_run_command(None, input, run_config()), 20)
            .unwrap();
        let mut log = commit_action(&mut drive, action);
        for at in [21, 22] {
            let action = drive.next_action(at, 64).unwrap();
            log.extend(commit_action(&mut drive, action));
        }
        let mut input = user_input(BlobRef::from_bytes(b"automated steering"));
        input[0].origin = Some("event".into());
        let action = drive
            .admit_command(
                CoreAgentCommand::RequestRunSteering {
                    submission_id: crate::SubmissionId::new("steer-1"),
                    requested_by: None,
                    run_id: crate::RunId::new(1),
                    input,
                },
                23,
            )
            .unwrap();
        log.extend(commit_action(&mut drive, action));
        let action = drive.next_action(24, 64).unwrap();
        log.extend(commit_action(&mut drive, action));
        let origins: Vec<_> = drive
            .state()
            .context
            .entries
            .iter()
            .map(|entry| entry.origin.as_deref())
            .collect();
        assert_eq!(origins, vec![Some("user:operator"), Some("event")]);
        let mut replayed = checkpoint.clone();
        for entry in &log {
            let stored = CoreAgentCodec.encode_entry(entry).unwrap();
            crate::apply_event(
                &mut replayed,
                &CoreAgentCodec.decode_entry(&stored).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(&replayed, drive.state());
        // An unknown origin is simply absent from the payload, and replays as unknown.
        fn remove_origin(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(map) => {
                    map.remove("origin");
                    for value in map.values_mut() {
                        remove_origin(value);
                    }
                }
                serde_json::Value::Array(values) => {
                    for value in values {
                        remove_origin(value);
                    }
                }
                _ => {}
            }
        }
        let mut unknown = checkpoint;
        for entry in &log {
            let mut stored = CoreAgentCodec.encode_entry(entry).unwrap();
            remove_origin(&mut stored.event.payload);
            crate::apply_event(&mut unknown, &CoreAgentCodec.decode_entry(&stored).unwrap())
                .unwrap();
        }
        assert!(
            unknown
                .context
                .entries
                .iter()
                .all(|entry| entry.origin.is_none())
        );
        let checkpoint_json = serde_json::to_value(drive.state()).unwrap();
        let restored: CoreAgentState = serde_json::from_value(checkpoint_json).unwrap();
        assert_eq!(&restored, drive.state());
    }

    fn commit_core_event_result(
        drive: &mut CoreAgentDrive,
        kind: CoreAgentEvent,
        observed_at_ms: u64,
    ) -> Result<Vec<CoreAgentEntry>, CoreAgentDriveError> {
        let proposal = CoreAgentEventProposal::new(CoreAgentJoins::default(), kind);
        let uncommitted = proposal.into_uncommitted(observed_at_ms);
        let event = CoreAgentCodec.encode_uncommitted(&uncommitted)?;
        let seq = drive.head().map_or(1, |position| position.seq.as_u64() + 1);
        let entry = StoredSessionEntry {
            position: SessionPosition {
                seq: crate::EventSeq::new(seq),
            },
            observed_at_ms: event.observed_at_ms,
            joins: event.joins,
            event: event.event,
        };
        drive.resume_appended(vec![entry])
    }

    fn context_edit_entry(
        entry_id: u64,
        key: Option<ContextEntryKey>,
        content: &'static [u8],
    ) -> ContextEntry {
        ContextEntry {
            entry_id: ContextEntryId::new(entry_id),
            key,
            kind: ContextEntryKind::ProviderOpaque,
            source: ContextEntrySource::ContextEdit,
            content: crate::ContentRef {
                content_ref: BlobRef::from_bytes(content),
                media_type: None,
                provider_kind: None,
            },
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
            supersedes: None,
        }
    }

    fn open_session(drive: &mut CoreAgentDrive) {
        open_session_with_config(drive, config());
    }

    fn open_session_with_config(drive: &mut CoreAgentDrive, config: SessionConfig) {
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config }, 10)
            .expect("open");
        commit_action(drive, open);
    }

    fn request_run(drive: &mut CoreAgentDrive, input_ref: BlobRef) {
        let request = drive
            .admit_command(
                request_run_command(None, user_input(input_ref), run_config()),
                20,
            )
            .expect("request run");
        commit_action(drive, request);
    }

    fn request_run_command(
        submission_id: Option<crate::SubmissionId>,
        input: Vec<ContextEntryInput>,
        run_config: RunConfig,
    ) -> CoreAgentCommand {
        CoreAgentCommand::RequestRun(RunRequestCommand {
            requested_by: None,
            notify_on_terminal: Vec::new(),
            submission_id,
            source: RunRequestSource::Input { input },
            run_config,
            model_facts: Default::default(),
        })
    }

    fn user_input(input_ref: BlobRef) -> Vec<ContextEntryInput> {
        vec![message_input(ContextMessageRole::User, input_ref)]
    }

    fn message_input(role: ContextMessageRole, content_ref: BlobRef) -> ContextEntryInput {
        ContextEntryInput {
            kind: ContextEntryKind::Message { role },
            content: crate::ContentRef {
                content_ref,
                media_type: None,
                provider_kind: None,
            },
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        }
    }

    fn provider_opaque_input(content_ref: BlobRef) -> ContextEntryInput {
        ContextEntryInput {
            kind: ContextEntryKind::ProviderOpaque,
            content: crate::ContentRef {
                content_ref,
                media_type: None,
                provider_kind: None,
            },
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        }
    }

    fn provider_opaque_input_with_tokens(content_ref: BlobRef, tokens: u32) -> ContextEntryInput {
        let mut input = provider_opaque_input(content_ref);
        input.token_estimate = Some(TokenEstimate {
            tokens,
            quality: TokenEstimateQuality::Estimated,
        });
        input
    }

    fn openai_compaction_input(content_ref: BlobRef) -> ContextEntryInput {
        ContextEntryInput {
            kind: ContextEntryKind::ProviderOpaque,
            content: crate::ContentRef {
                content_ref,
                media_type: Some("application/json".to_owned()),
                provider_kind: Some(OPENAI_RESPONSES_COMPACTION_PROVIDER_KIND.to_owned()),
            },
            preview: Some("OpenAI Responses compaction item".to_owned()),
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        }
    }

    fn instruction_input(content_ref: BlobRef) -> ContextEntryInput {
        ContextEntryInput {
            kind: ContextEntryKind::Instructions,
            content: crate::ContentRef::text(content_ref),
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        }
    }

    const TEST_CATALOG_KEY: &str = "test.catalog";

    fn catalog_input(content_ref: BlobRef) -> ContextEntryInput {
        ContextEntryInput {
            kind: ContextEntryKind::Catalog {
                title: "Test catalog".to_owned(),
            },
            content: crate::ContentRef {
                content_ref,
                media_type: None,
                provider_kind: None,
            },
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        }
    }

    fn drive_until_generate(drive: &mut CoreAgentDrive) -> LlmGenerationRequest {
        drive_until_generate_with_planned_event(drive).1
    }

    fn test_tool_id(name: &str) -> ToolId {
        ToolId::new(match name {
            "await" => "concurrency.await",
            "cancel" => "concurrency.cancel",
            "detach" => "concurrency.detach",
            "mcp_echo__hello" => "mcp_echo",
            other => other,
        })
    }

    fn test_tool_spec(tool_name: &str) -> ToolSpec {
        ToolSpec {
            id: test_tool_id(tool_name),
            execution: Default::default(),
            kind: ToolKind::Function(FunctionToolSpec {
                description_ref: None,
                input_schema_ref: BlobRef::from_bytes(br#"{"type":"object"}"#),
                output_schema_ref: None,
                strict: None,
                provider_options_ref: None,
            }),
            parallelism: ToolParallelism::ParallelSafe,
        }
    }

    fn install_test_tool(drive: &mut CoreAgentDrive, tool_name: &str) {
        let spec = test_tool_spec(tool_name);
        let action = drive
            .admit_command(
                CoreAgentCommand::ReplaceTools {
                    expected_revision: Some(drive.state().tooling.revision),
                    tools: std::collections::BTreeMap::from([(spec.id.clone(), spec)]),
                },
                15,
            )
            .expect("replace tools");
        commit_action(drive, action);
    }

    fn drive_until_tool_batch_request(
        drive: &mut CoreAgentDrive,
        request: LlmGenerationRequest,
        tool_name: &str,
    ) -> ToolInvocationBatchRequest {
        let tool_call = ObservedToolCall {
            call_id: crate::ToolCallId::new("call_wait"),
            target: Some(test_tool_id(tool_name).into()),
            tool_name: ToolName::new(tool_name),
            provider_kind: None,
            arguments_ref: BlobRef::from_bytes(br#"{"wait":true}"#),
            native_call_ref: None,
        };
        drive_until_tool_batch_request_with_calls(drive, request, vec![tool_call])
    }

    fn drive_until_tool_batch_request_with_calls(
        drive: &mut CoreAgentDrive,
        request: LlmGenerationRequest,
        tool_calls: Vec<ObservedToolCall>,
    ) -> ToolInvocationBatchRequest {
        let resumed = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: request.run_id,
                    turn_id: request.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: None,
                    rejected_entry_ids: Vec::new(),
                    context_entries: Vec::new(),
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: Some("resp-tool".to_owned()),
                        finish: LlmFinish::ToolCalls,
                        usage: None,
                        tool_calls,
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                80,
            )
            .expect("resume generation");
        commit_action(drive, resumed);

        for observed_at_ms in 81..120 {
            let action = drive.next_action(observed_at_ms, 64).expect("next action");
            if let CoreAgentAction::InvokeTools { request } = action {
                return request;
            }
            commit_action(drive, action);
        }
        panic!("drive did not emit a tool invocation");
    }

    fn drive_to_single_tool_invocation(drive: &mut CoreAgentDrive) -> ToolInvocationBatchRequest {
        open_session(drive);
        install_test_tool(drive, "await");
        request_run(drive, BlobRef::from_bytes(b"input"));
        let request = drive_until_generate(drive);
        drive_until_tool_batch_request(drive, request, "await")
    }

    #[test]
    fn tool_batch_carries_admitted_runtime_policies_and_active_environment() {
        let session_id = SessionId::new("session-environment-runtime");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let mut session_config = config();
        let environments = crate::EnvironmentsFeature {
            selection: true,
            environments: vec![crate::EnvironmentAttachment {
                environment_id: "environment-a".to_owned(),
                default: false,
                access: crate::EnvironmentAccess::Exec,
                working_directory: Some("/srv".to_owned()),
            }],
            ..crate::EnvironmentsFeature::default()
        };
        session_config.features.environments = Some(environments.clone());
        session_config.features.subagents = Some(test_subagents_feature());
        session_config.features.code_mode = Some(crate::CodeModeFeature::default());
        open_session_with_config(&mut drive, session_config);
        let set_active = drive
            .admit_command(
                CoreAgentCommand::SetActiveEnvironment {
                    environment_id: crate::EnvironmentId::new("environment-a"),
                },
                11,
            )
            .expect("set active environment");
        commit_action(&mut drive, set_active);
        install_test_tool(&mut drive, "environment_read");
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(&mut drive);
        let request = drive_until_tool_batch_request(&mut drive, generation, "environment_read");

        assert_eq!(
            request.active_environment_id,
            Some(crate::EnvironmentId::new("environment-a"))
        );
        assert_eq!(request.environment_policy, Some(environments));
        assert_eq!(request.subagents_policy, Some(test_subagents_feature()));
        assert_eq!(
            request.code_mode_policy,
            Some(crate::CodeModeFeature::default())
        );
    }

    #[test]
    fn code_mode_configuration_and_revocation_replay() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("code-config"), CoreAgentState::new());
        open_session(&mut drive);
        let checkpoint = drive.state().clone();
        let mut entries = Vec::new();
        for feature in [
            Some(crate::CodeModeFeature {
                allowed_tools: Some(vec!["concurrency.sleep".into()]),
                limits: crate::CodeModeLimits {
                    timeout_ms: 500,
                    ..Default::default()
                },
                ..Default::default()
            }),
            None,
        ] {
            let mut config = drive.state().lifecycle.config.clone().unwrap();
            config.features.code_mode = feature.clone();
            let action = drive
                .admit_command(
                    CoreAgentCommand::ReplaceSessionConfig {
                        expected_revision: Some(drive.state().lifecycle.config_revision),
                        config,
                    },
                    20,
                )
                .unwrap();
            entries.extend(commit_action(&mut drive, action));
            assert_eq!(
                drive
                    .state()
                    .lifecycle
                    .config
                    .as_ref()
                    .unwrap()
                    .features
                    .code_mode,
                feature
            );
        }
        let mut replayed = checkpoint;
        for entry in entries {
            let stored = CoreAgentCodec.encode_entry(&entry).unwrap();
            crate::apply_event(
                &mut replayed,
                &CoreAgentCodec.decode_entry(&stored).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(&replayed, drive.state());
    }

    #[test]
    fn code_mode_model_presentation_rebuilds_from_replayed_admission() {
        let session_id = SessionId::new("code-presentation");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let mut session_config = config();
        session_config.features.code_mode = Some(crate::CodeModeFeature {
            allowed_tools: Some(vec!["concurrency.await".into()]),
            ..Default::default()
        });
        open_session_with_config(&mut drive, session_config);
        install_test_tool(&mut drive, "await");
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let checkpoint = drive.state().clone();
        let mut entries = Vec::new();
        let mut original = None;
        for now in 21..80 {
            match drive.next_action(now, 64).unwrap() {
                CoreAgentAction::GenerateLlm { request } => {
                    original = Some(request);
                    break;
                }
                action => entries.extend(commit_action(&mut drive, action)),
            }
        }
        let original = original.expect("generation");
        assert_eq!(
            original.request.code_mode.as_ref().unwrap().allowed_tools,
            [ToolId::new("concurrency.await")].into_iter().collect()
        );
        let mut replayed = checkpoint;
        for entry in entries {
            let stored = CoreAgentCodec.encode_entry(&entry).unwrap();
            crate::apply_event(
                &mut replayed,
                &CoreAgentCodec.decode_entry(&stored).unwrap(),
            )
            .unwrap();
        }
        let mut restored = CoreAgentDrive::from_replayed(session_id, replayed);
        let CoreAgentAction::GenerateLlm { request } = restored.next_action(81, 64).unwrap() else {
            panic!("replayed pending generation");
        };
        assert_eq!(request, original);
    }

    #[test]
    fn configuring_a_new_default_activates_an_unselected_session_and_replays() {
        for initially_attached in [false, true] {
            let mut drive = CoreAgentDrive::from_replayed(
                SessionId::new("session-default"),
                CoreAgentState::new(),
            );
            let attachment = |id: &str, default| crate::EnvironmentAttachment {
                environment_id: id.to_owned(),
                default,
                access: crate::EnvironmentAccess::Read,
                working_directory: None,
            };
            let mut initial = config();
            if initially_attached {
                initial.features.environments = Some(crate::EnvironmentsFeature {
                    environments: vec![attachment("environment-a", false)],
                    ..Default::default()
                });
            }
            open_session_with_config(&mut drive, initial);
            let checkpoint = drive.state().clone();
            let mut log = Vec::new();
            let mut updated = drive.state().lifecycle.config.clone().unwrap();
            updated.features.environments = Some(crate::EnvironmentsFeature {
                environments: vec![attachment("environment-a", true)],
                ..Default::default()
            });
            let action = drive
                .admit_command(
                    CoreAgentCommand::ReplaceSessionConfig {
                        expected_revision: Some(drive.state().lifecycle.config_revision),
                        config: updated.clone(),
                    },
                    20,
                )
                .unwrap();
            log.extend(commit_action(&mut drive, action));
            assert_eq!(
                drive
                    .state()
                    .environment
                    .active_environment_id
                    .as_ref()
                    .map(|id| id.as_str()),
                Some("environment-a")
            );

            // Clearing is intentional: an unchanged default must not reactivate
            // during retries or unrelated attachment changes.
            let clear = drive
                .admit_command(CoreAgentCommand::ClearActiveEnvironment, 21)
                .unwrap();
            log.extend(commit_action(&mut drive, clear));
            let retry = drive
                .admit_command(
                    CoreAgentCommand::ReplaceSessionConfig {
                        expected_revision: None,
                        config: updated.clone(),
                    },
                    22,
                )
                .unwrap();
            assert!(matches!(retry, CoreAgentAction::Idle));
            updated
                .features
                .environments
                .as_mut()
                .unwrap()
                .environments
                .push(attachment("environment-b", false));
            let unrelated = drive
                .admit_command(
                    CoreAgentCommand::ReplaceSessionConfig {
                        expected_revision: None,
                        config: updated.clone(),
                    },
                    23,
                )
                .unwrap();
            log.extend(commit_action(&mut drive, unrelated));
            assert_eq!(drive.state().environment.active_environment_id, None);

            let attachments = &mut updated.features.environments.as_mut().unwrap().environments;
            attachments[0].default = false;
            attachments[1].default = true;
            let changed_default = drive
                .admit_command(
                    CoreAgentCommand::ReplaceSessionConfig {
                        expected_revision: None,
                        config: updated,
                    },
                    24,
                )
                .unwrap();
            log.extend(commit_action(&mut drive, changed_default));
            assert_eq!(
                drive
                    .state()
                    .environment
                    .active_environment_id
                    .as_ref()
                    .map(|id| id.as_str()),
                Some("environment-b")
            );

            let mut replayed = checkpoint;
            for entry in log {
                let stored = CoreAgentCodec.encode_entry(&entry).unwrap();
                crate::apply_event(
                    &mut replayed,
                    &CoreAgentCodec.decode_entry(&stored).unwrap(),
                )
                .unwrap();
            }
            assert_eq!(&replayed, drive.state());
        }
    }

    #[test]
    fn config_replace_clears_an_active_environment_that_is_no_longer_attached() {
        let session_id = SessionId::new("session-environment-detach");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let attachment = |id: &str| crate::EnvironmentAttachment {
            environment_id: id.to_owned(),
            default: false,
            access: crate::EnvironmentAccess::Read,
            working_directory: None,
        };
        let mut session_config = config();
        session_config.features.environments = Some(crate::EnvironmentsFeature {
            environments: vec![attachment("environment-a"), attachment("environment-b")],
            ..crate::EnvironmentsFeature::default()
        });
        open_session_with_config(&mut drive, session_config.clone());

        let unlisted = drive.admit_command(
            CoreAgentCommand::SetActiveEnvironment {
                environment_id: crate::EnvironmentId::new("environment-c"),
            },
            10,
        );
        assert!(
            unlisted.is_err(),
            "an unattached environment cannot be activated"
        );
        let set_active = drive
            .admit_command(
                CoreAgentCommand::SetActiveEnvironment {
                    environment_id: crate::EnvironmentId::new("environment-a"),
                },
                11,
            )
            .expect("set active environment");
        commit_action(&mut drive, set_active);

        // Dropping the default only: the live selection is untouched.
        let mut narrowed = session_config.clone();
        narrowed
            .features
            .environments
            .as_mut()
            .unwrap()
            .environments[1]
            .default = true;
        let replace = drive
            .admit_command(
                CoreAgentCommand::ReplaceSessionConfig {
                    expected_revision: None,
                    config: narrowed.clone(),
                },
                12,
            )
            .expect("replace config keeping the active attachment");
        commit_action(&mut drive, replace);
        assert_eq!(
            drive.state().environment.active_environment_id,
            Some(crate::EnvironmentId::new("environment-a"))
        );

        // Removing the active attachment clears the pointer in the same batch.
        narrowed
            .features
            .environments
            .as_mut()
            .unwrap()
            .environments
            .remove(0);
        let replace = drive
            .admit_command(
                CoreAgentCommand::ReplaceSessionConfig {
                    expected_revision: None,
                    config: narrowed,
                },
                13,
            )
            .expect("replace config dropping the active attachment");
        commit_action(&mut drive, replace);
        assert_eq!(drive.state().environment.active_environment_id, None);
    }

    #[test]
    fn a_put_fills_the_pointer_it_leaves_empty_only_with_a_new_default() {
        fn attachment(id: &str, default: bool) -> crate::EnvironmentAttachment {
            crate::EnvironmentAttachment {
                environment_id: id.to_owned(),
                default,
                access: crate::EnvironmentAccess::Read,
                working_directory: None,
            }
        }
        fn attaching(attachments: Vec<crate::EnvironmentAttachment>) -> SessionConfig {
            let mut document = config();
            document.features.environments = Some(crate::EnvironmentsFeature {
                environments: attachments,
                ..Default::default()
            });
            document
        }
        fn put(logged: &mut LoggedDrive, config: SessionConfig) {
            logged.admit(CoreAgentCommand::ReplaceSessionConfig {
                expected_revision: None,
                config,
            });
        }
        let active = |logged: &LoggedDrive| {
            logged
                .drive
                .state()
                .environment
                .active_environment_id
                .as_ref()
                .map(|id| id.as_str().to_owned())
        };
        let session_on_a = || {
            let mut logged = LoggedDrive::open(attaching(vec![attachment("a", false)]), &[]);
            logged.admit(CoreAgentCommand::SetActiveEnvironment {
                environment_id: crate::EnvironmentId::new("a"),
            });
            logged
        };

        // A swap clears the old machine and lands on the new default.
        let mut logged = session_on_a();
        put(&mut logged, attaching(vec![attachment("b", true)]));
        assert_eq!(active(&logged).as_deref(), Some("b"));
        logged.assert_replays(|_| {});

        // Removing the machine with no new default leaves nothing active.
        let mut logged = session_on_a();
        put(&mut logged, attaching(vec![attachment("b", false)]));
        assert_eq!(active(&logged), None);

        // A live selection the document keeps is never overridden.
        let mut logged = session_on_a();
        put(
            &mut logged,
            attaching(vec![attachment("a", false), attachment("b", true)]),
        );
        assert_eq!(active(&logged).as_deref(), Some("a"));

        // Nothing active plus a new default ends active.
        let mut logged = LoggedDrive::open(config(), &[]);
        put(&mut logged, attaching(vec![attachment("b", true)]));
        assert_eq!(active(&logged).as_deref(), Some("b"));

        // An unchanged default never reactivates after an explicit deactivation,
        // even when the same put edits the attachments around it.
        logged.admit(CoreAgentCommand::ClearActiveEnvironment);
        put(
            &mut logged,
            attaching(vec![attachment("b", true), attachment("c", false)]),
        );
        assert_eq!(active(&logged), None);
        logged.assert_replays(|_| {});
    }

    fn test_subagents_feature() -> crate::SubagentsFeature {
        crate::SubagentsFeature {
            agents: vec![crate::SubagentAgentConfig {
                profile_id: "reviewer".to_owned(),
            }],
            ..crate::SubagentsFeature::default()
        }
    }

    fn completed_tool_result(request: &ToolInvocationBatchRequest) -> ToolInvocationBatchResult {
        ToolInvocationBatchResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            batch_id: request.batch_id,
            results: vec![ToolInvocationResult {
                attachments: Vec::new(),
                duration_ms: None,
                output_bytes: None,
                truncated: false,
                call_id: request.calls[0].call_id.clone(),
                status: ToolCallStatus::Succeeded,
                output_ref: Some(BlobRef::from_bytes(b"wait completed")),
                model_visible_context_entries: vec![
                    ToolInvocationResult::tool_result_context_entry(
                        &request.calls[0].call_id,
                        ToolCallStatus::Succeeded,
                        BlobRef::from_bytes(b"wait completed"),
                    ),
                ],
                error_ref: None,
                effects: vec![ToolEffect {
                    kind: "test".to_owned(),
                    data: Default::default(),
                    refs: Default::default(),
                }],
            }],
        }
    }

    /// The promise the shared parked-await fixtures wait on; an await must
    /// name at least one run-scoped, model-owned promise.
    const WAIT_PROMISE_ID: &str = "promise_1";

    fn wait_await_spec() -> AwaitSpec {
        AwaitSpec {
            promise_ids: vec![crate::PromiseId::new(WAIT_PROMISE_ID)],
            mode: AwaitMode::All,
            deadline_at_ms: Some(90),
        }
    }

    fn insert_wait_promise(drive: &mut CoreAgentDrive, run_id: crate::RunId) {
        let promise_id = crate::PromiseId::new(WAIT_PROMISE_ID);
        drive.state.promises.promises.insert(
            promise_id.clone(),
            crate::Promise {
                promise_id,
                source: crate::PromiseSource::Timer {
                    fire_at_ms: u64::MAX,
                },
                scope: crate::PromiseScope::Run { run_id },
                ownership: crate::PromiseOwnership::Model,
                status: crate::PromiseStatus::Pending,
                payload_ref: None,
                error_ref: None,
                deadline_at_ms: None,
            },
        );
    }

    /// Park the single tool invocation on the shared wait promise.
    fn park_on_wait_promise(
        drive: &mut CoreAgentDrive,
        request: &ToolInvocationBatchRequest,
    ) -> ToolBatchOutcome {
        insert_wait_promise(drive, request.run_id);
        parked_await_outcome(request)
    }

    fn parked_await_outcome(request: &ToolInvocationBatchRequest) -> ToolBatchOutcome {
        parked_await_outcome_with_spec(request, wait_await_spec())
    }

    fn parked_await_outcome_with_spec(
        request: &ToolInvocationBatchRequest,
        spec: AwaitSpec,
    ) -> ToolBatchOutcome {
        ToolBatchOutcome::Parked {
            batch_id: request.batch_id,
            call_id: request.calls[0].call_id.clone(),
            completed_results: Vec::new(),
            spec,
        }
    }

    fn unpark_tool_batch_command(request: &ToolInvocationBatchRequest) -> CoreAgentCommand {
        unpark_tool_batch_command_with_claim(request, AwaitOutcome::Timeout)
    }

    fn unpark_tool_batch_command_with_claim(
        request: &ToolInvocationBatchRequest,
        claim: AwaitOutcome,
    ) -> CoreAgentCommand {
        CoreAgentCommand::UnparkToolBatch(crate::UnparkToolBatchCommand {
            run_id: request.run_id,
            batch_id: request.batch_id,
            claim,
            claim_observed_at_ms: 91,
            output: ToolBatchUnparkOutput::AwaitTool {
                result_ref: BlobRef::from_bytes(b"await output"),
                additional_context: Vec::new(),
                attachments: Vec::new(),
            },
        })
    }

    fn drive_until_generate_with_planned_event(
        drive: &mut CoreAgentDrive,
    ) -> (TurnEvent, LlmGenerationRequest) {
        let mut planned = None;
        for observed_at_ms in 21..80 {
            let action = drive.next_action(observed_at_ms, 64).expect("next action");
            if let CoreAgentAction::GenerateLlm { request } = action {
                return (
                    planned.expect("drive emitted generation without planned event"),
                    request,
                );
            }
            let entries = commit_action(drive, action);
            for entry in entries {
                if let CoreAgentEvent::Turn(event @ TurnEvent::Planned { .. }) = entry.event {
                    planned = Some(event);
                }
            }
        }
        panic!("drive did not emit an LLM action");
    }

    fn openai_items(request: &LlmGenerationRequest) -> &[ContextEntry] {
        &request.request.context.entries
    }

    fn planned_event_size_for_context_entry_count(count: usize) -> (usize, usize) {
        let session_id = SessionId::new(format!("session-context-{count}"));
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        for index in 0..count {
            let action = drive
                .admit_command(
                    CoreAgentCommand::UpsertContext {
                        expected_revision: None,
                        key: ContextEntryKey::new(format!("context.entry.{index:04}")),
                        entry: provider_opaque_input(BlobRef::from_bytes(
                            format!("context entry {index}").as_bytes(),
                        )),
                    },
                    20 + index as u64,
                )
                .expect("context edit");
            commit_action(&mut drive, action);
        }
        request_run(&mut drive, BlobRef::from_bytes(b"user"));

        let (planned, request) = drive_until_generate_with_planned_event(&mut drive);
        let planned_size = serde_json::to_vec(&planned)
            .expect("serialize planned event")
            .len();
        (planned_size, request.request.context.entries.len())
    }

    #[test]
    fn planned_turn_event_and_state_store_metadata_only() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));

        let (planned, request) = drive_until_generate_with_planned_event(&mut drive);
        let TurnEvent::Planned {
            ref request_fingerprint,
            config_revision,
            context_revision,
            toolset_revision,
            ..
        } = planned
        else {
            panic!("expected planned event");
        };
        assert_eq!(request_fingerprint, &request.request.request_fingerprint);
        assert_eq!(config_revision, drive.state().lifecycle.config_revision);
        assert_eq!(context_revision, request.request.context.context_revision);
        assert_eq!(toolset_revision, drive.state().tooling.revision);

        let planned_json = serde_json::to_value(&planned).expect("serialize planned event");
        let planned_object = planned_json
            .get("planned")
            .and_then(serde_json::Value::as_object)
            .expect("planned event object");
        assert!(!planned_object.contains_key("request"));
        assert!(!planned_object.contains_key("context"));
        assert!(!planned_object.contains_key("tools"));

        let active_run = drive.state().runs.active.as_ref().expect("active run");
        let active_turn = active_run.turns.get(&request.turn_id).expect("active turn");
        assert!(active_turn.planned_request.is_some());
        let turn_state = serde_json::to_value(active_turn).expect("serialize turn state");
        let turn_object = turn_state.as_object().expect("turn state object");
        assert!(!turn_object.contains_key("request"));
        assert!(turn_object.contains_key("planned_request"));
    }

    #[test]
    fn planned_request_rebuilds_from_durable_events() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let mut entries = Vec::new();

        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        entries.extend(commit_action(&mut drive, open));
        let request_run = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        entries.extend(commit_action(&mut drive, request_run));

        let request = loop {
            let action = drive.next_action(30, 64).expect("next action");
            if let CoreAgentAction::GenerateLlm { request } = action {
                break request;
            }
            entries.extend(commit_action(&mut drive, action));
        };

        let rebuilt = rebuild_llm_request_for_planned_turn(&entries, request.turn_id)
            .expect("rebuild request")
            .expect("planned request exists");
        assert_eq!(rebuilt, request.request);
    }

    #[test]
    fn planned_turn_event_size_does_not_scale_with_active_context() {
        let (small_event_size, small_context_len) = planned_event_size_for_context_entry_count(1);
        let (large_event_size, large_context_len) = planned_event_size_for_context_entry_count(80);

        assert!(large_context_len > small_context_len + 70);
        assert!(
            large_event_size.abs_diff(small_event_size) < 32,
            "planned event size should be fixed-ish: small={small_event_size} large={large_event_size}"
        );
    }

    #[test]
    fn native_run_output_replays_from_recorded_events_without_blob_access() {
        let session_id = SessionId::new("native-output-replay");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        open_session(&mut drive);
        let action = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .unwrap();
        commit_action(&mut drive, action);
        let request = drive_until_generate(&mut drive);
        let checkpoint = serde_json::to_vec(drive.state()).unwrap();
        let mut message = message_input(
            ContextMessageRole::Assistant,
            BlobRef::from_bytes(b"opaque native bytes"),
        );
        message.content.media_type = Some("application/json".into());
        message.content.provider_kind = Some("provider.message".into());
        message.provenance_ref = Some(BlobRef::from_bytes(b"origin artifact"));
        let expected = message.content.clone();
        let action = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: request.run_id,
                    turn_id: request.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: None,
                    rejected_entry_ids: Vec::new(),
                    context_entries: vec![message],
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: None,
                        finish: LlmFinish::Stop,
                        usage: None,
                        tool_calls: vec![],
                        approval_requests: vec![],
                        context_token_estimate: None,
                    },
                },
                30,
            )
            .unwrap();
        let mut events = commit_action(&mut drive, action);
        for now in 31..40 {
            let action = drive.next_action(now, 64).unwrap();
            if matches!(action, CoreAgentAction::Idle) {
                break;
            }
            events.extend(commit_action(&mut drive, action));
        }
        assert_eq!(
            drive.state().runs.finished.last().unwrap().output.as_ref(),
            Some(&expected)
        );
        let mut replayed =
            CoreAgentDrive::from_replayed(session_id, serde_json::from_slice(&checkpoint).unwrap());
        replayed
            .resume_appended(
                events
                    .iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .unwrap();
        assert_eq!(replayed.state(), drive.state());
        assert_eq!(
            replayed
                .state()
                .runs
                .finished
                .last()
                .unwrap()
                .output
                .as_ref(),
            Some(&expected)
        );
    }

    #[test]
    fn final_output_retains_native_encoding_without_interpreting_payload() {
        let mut message = message_input(
            ContextMessageRole::Assistant,
            BlobRef::from_bytes(b"native payload"),
        );
        message.content.media_type = Some("application/json".to_owned());
        message.content.provider_kind = Some("provider.native_message".to_owned());
        let output = final_output(&[message.clone()]).expect("final output");
        assert_eq!(output, message.content.clone());
        let event = crate::RunEvent::Completed {
            run_id: RunId::new(1),
            output: Some(output.clone()),
        };
        let encoded = serde_json::to_vec(&event).expect("encode completion");
        let decoded: crate::RunEvent = serde_json::from_slice(&encoded).expect("decode completion");
        assert_eq!(decoded, event);
        // A run owns a durable descriptor, independent of active context entries.
        message.content.content_ref = BlobRef::from_bytes(b"replacement");
        assert_ne!(output.content_ref, message.content.content_ref);
    }

    #[test]
    fn request_run_rejects_non_user_message_input() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);

        let error = drive
            .admit_command(
                request_run_command(
                    None,
                    vec![message_input(
                        ContextMessageRole::Assistant,
                        BlobRef::from_bytes(b"assistant"),
                    )],
                    run_config(),
                ),
                20,
            )
            .expect_err("assistant run input must be rejected");

        let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error else {
            panic!("expected rejected command");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
        assert!(rejection.message.contains("run input cannot supply"));
    }

    #[test]
    fn request_run_accepts_provider_opaque_native_input() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);

        let action = drive
            .admit_command(
                request_run_command(
                    None,
                    vec![provider_opaque_input(BlobRef::from_bytes(b"native"))],
                    run_config(),
                ),
                20,
            )
            .expect("provider-opaque run input");
        commit_action(&mut drive, action);

        assert_eq!(drive.state().runs.queued.len(), 1);
        assert!(matches!(
            drive.state().runs.queued[0].source.input()[0].kind,
            ContextEntryKind::ProviderOpaque
        ));
    }

    #[test]
    fn provider_opaque_approval_request_is_never_a_final_output() {
        let opaque_ref = BlobRef::from_bytes(b"mcp approval request");
        let entries = vec![provider_opaque_input(opaque_ref)];

        assert_eq!(final_output(&entries), None);
    }

    #[test]
    fn upsert_context_accepts_provider_opaque_entry() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        let key = ContextEntryKey::new("client.native");

        let action = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: key.clone(),
                    entry: provider_opaque_input(BlobRef::from_bytes(b"native")),
                },
                20,
            )
            .expect("provider-opaque context edit");
        commit_action(&mut drive, action);

        assert_eq!(drive.state().context.entries.len(), 1);
        let entry = &drive.state().context.entries[0];
        assert_eq!(entry.key.as_ref(), Some(&key));
        assert!(matches!(entry.kind, ContextEntryKind::ProviderOpaque));
        assert!(matches!(entry.source, ContextEntrySource::ContextEdit));
    }

    fn upsert(drive: &mut CoreAgentDrive, key: &str, entry: ContextEntryInput, at: u64) {
        let action = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new(key),
                    entry,
                },
                at,
            )
            .expect("context upsert");
        commit_action(drive, action);
    }

    fn client_catalog_input(title: &str, content_ref: BlobRef) -> ContextEntryInput {
        ContextEntryInput {
            kind: ContextEntryKind::Catalog {
                title: title.to_owned(),
            },
            content: crate::ContentRef {
                content_ref,
                media_type: Some("text/markdown".to_owned()),
                provider_kind: None,
            },
            preview: Some(title.to_owned()),
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        }
    }

    fn entry_ids(drive: &CoreAgentDrive) -> Vec<u64> {
        drive
            .state()
            .context
            .entries
            .iter()
            .map(|entry| entry.entry_id.as_u64())
            .collect()
    }

    #[test]
    fn keyed_catalog_upsert_supersedes_and_keeps_the_previous_version() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);
        upsert(
            &mut drive,
            TEST_CATALOG_KEY,
            catalog_input(BlobRef::from_bytes(b"v1")),
            20,
        );
        upsert(
            &mut drive,
            "client.native",
            provider_opaque_input(BlobRef::from_bytes(b"hello")),
            21,
        );
        upsert(
            &mut drive,
            TEST_CATALOG_KEY,
            catalog_input(BlobRef::from_bytes(b"v2")),
            30,
        );

        // v1 (1), the client entry (2), v2 (3): nothing before v2 moved.
        assert_eq!(entry_ids(&drive), vec![1, 2, 3]);
        let state = drive.state();
        let v1 = &state.context.entries[0];
        let v2 = &state.context.entries[2];
        assert_eq!(v1.supersedes, None);
        assert_eq!(v2.supersedes, Some(v1.entry_id));
        assert!(crate::is_superseded_context_entry(state, v1.entry_id));
        assert!(!crate::is_superseded_context_entry(state, v2.entry_id));
        assert_eq!(
            crate::current_context_entry(state, &ContextEntryKey::new(TEST_CATALOG_KEY))
                .map(|entry| entry.entry_id),
            Some(v2.entry_id)
        );

        // Both versions render, in id order; only the stale one is compactable.
        let planned = crate::core::components::context::planned_context_entry_ids(state);
        assert_eq!(
            planned.iter().map(|id| id.as_u64()).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let compactable = crate::core::components::context::compactable_context_entry_ids(state);
        assert!(compactable.contains(&v1.entry_id));
        assert!(!compactable.contains(&v2.entry_id));

        // An identical put is a no-op.
        let noop = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new(TEST_CATALOG_KEY),
                    entry: catalog_input(BlobRef::from_bytes(b"v2")),
                },
                40,
            )
            .expect("no-op upsert");
        assert!(matches!(noop, CoreAgentAction::Idle));
    }

    #[test]
    fn catalog_metadata_refresh_keeps_position_supersession_and_replays() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("metadata"), CoreAgentState::new());
        open_session(&mut drive);
        upsert(
            &mut drive,
            TEST_CATALOG_KEY,
            catalog_input(BlobRef::from_bytes(b"v1")),
            20,
        );
        let mut input = catalog_input(BlobRef::from_bytes(b"v2"));
        upsert(&mut drive, TEST_CATALOG_KEY, input.clone(), 21);
        let checkpoint = drive.state().clone();
        let previous = checkpoint.context.entries.last().unwrap().clone();
        input.provenance_ref = Some(BlobRef::from_bytes(b"updated diagnostics"));
        let action = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new(TEST_CATALOG_KEY),
                    entry: input.clone(),
                },
                22,
            )
            .unwrap();
        let log = commit_action(&mut drive, action);
        assert_eq!(entry_ids(&drive), vec![1, 2]);
        let updated = drive.state().context.entries.last().unwrap();
        assert_eq!(updated.entry_id, previous.entry_id);
        assert_eq!(updated.content, previous.content);
        assert_eq!(updated.supersedes, previous.supersedes);
        assert_eq!(updated.provenance_ref, input.provenance_ref);
        // The metadata path must not become an in-place rewrite of model text
        // or of the update marker, nor edit a superseded version.
        let mut changed_text = updated.clone();
        changed_text.content.content_ref = BlobRef::from_bytes(b"forged text");
        let mut changed_link = updated.clone();
        changed_link.supersedes = None;
        for invalid in [
            changed_text,
            changed_link,
            drive.state().context.entries[0].clone(),
        ] {
            assert!(matches!(
                crate::core::components::context::validate_entry_replacement(
                    drive.state(),
                    &invalid
                ),
                Err(DomainError::InvariantViolation(_))
            ));
        }
        let mut replayed = checkpoint;
        for event in &log {
            let stored = CoreAgentCodec.encode_entry(event).unwrap();
            crate::apply_event(
                &mut replayed,
                &CoreAgentCodec.decode_entry(&stored).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(&replayed, drive.state());
        let noop = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new(TEST_CATALOG_KEY),
                    entry: input,
                },
                23,
            )
            .unwrap();
        assert!(matches!(noop, CoreAgentAction::Idle));
    }

    #[test]
    fn catalog_keys_supersede_independently_and_replay_text_and_provenance() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("catalogs"), CoreAgentState::new());
        open_session(&mut drive);
        let checkpoint = drive.state().clone();
        let mut first = client_catalog_input("Menu", BlobRef::from_bytes(b"old text"));
        first.provenance_ref = Some(BlobRef::from_bytes(b"old source"));
        let mut second = client_catalog_input("Menu", BlobRef::from_bytes(b"new text"));
        second.provenance_ref = Some(BlobRef::from_bytes(b"new source"));
        let mut log = Vec::new();
        for (index, (key, entry)) in [
            ("runtime.catalog.a", first.clone()),
            ("client.catalog", first.clone()),
            ("runtime.catalog.a", second.clone()),
        ]
        .into_iter()
        .enumerate()
        {
            let action = drive
                .admit_command(
                    CoreAgentCommand::UpsertContext {
                        expected_revision: None,
                        key: ContextEntryKey::new(key),
                        entry,
                    },
                    20 + index as u64,
                )
                .unwrap();
            log.extend(commit_action(&mut drive, action));
        }
        let expected = std::collections::BTreeMap::from([
            (ContextEntryKey::new("runtime.catalog.a"), second),
            (ContextEntryKey::new("client.catalog"), first.clone()),
        ]);
        assert_eq!(crate::current_catalog_inputs(drive.state()), expected);
        let entries = &drive.state().context.entries;
        assert_eq!(entries[1].supersedes, None);
        assert_eq!(entries[2].supersedes, Some(entries[0].entry_id));
        assert_eq!(entries[0].content, first.content);
        assert_eq!(entries[0].provenance_ref, first.provenance_ref);

        let mut replayed = checkpoint;
        for entry in &log {
            let stored = CoreAgentCodec.encode_entry(entry).unwrap();
            crate::apply_event(
                &mut replayed,
                &CoreAgentCodec.decode_entry(&stored).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(&replayed, drive.state());
        assert_eq!(crate::current_catalog_inputs(&replayed), expected);
        let action = drive
            .admit_command(
                CoreAgentCommand::RemoveContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("runtime.catalog.a"),
                },
                30,
            )
            .unwrap();
        commit_action(&mut drive, action);
        assert_eq!(
            crate::current_catalog_inputs(drive.state()),
            std::collections::BTreeMap::from([(ContextEntryKey::new("client.catalog"), first)])
        );
    }

    #[test]
    fn catalog_history_survives_publication_and_historical_eviction_replays() {
        let id = SessionId::new("catalog-history");
        let mut drive = CoreAgentDrive::from_replayed(id.clone(), CoreAgentState::new());
        open_session(&mut drive);
        let mut replayed = drive.state().clone();
        let mut legacy = drive.state().clone();
        for version in 1..=9 {
            let action = drive
                .admit_command(
                    CoreAgentCommand::UpsertContext {
                        expected_revision: None,
                        key: ContextEntryKey::new(TEST_CATALOG_KEY),
                        entry: catalog_input(BlobRef::from_bytes(&[version])),
                    },
                    u64::from(version) + 10,
                )
                .unwrap();
            let entries = commit_action(&mut drive, action);
            let [entry] = entries.as_slice() else {
                panic!("expected one catalog publication");
            };
            let mut stored = CoreAgentCodec.encode_entry(entry).unwrap();
            crate::apply_event(
                &mut replayed,
                &CoreAgentCodec.decode_entry(&stored).unwrap(),
            )
            .unwrap();
            let applied = stored.event.payload["context"]["entries_applied"]
                .as_object_mut()
                .unwrap();
            assert_eq!(
                applied.remove("retain_catalog_history"),
                (version > 1).then_some(true.into())
            );
            crate::apply_event(&mut legacy, &CoreAgentCodec.decode_entry(&stored).unwrap())
                .unwrap();
        }
        assert_eq!(&replayed, drive.state());
        assert_eq!(entry_ids(&drive), (1..=9).collect::<Vec<_>>());
        for pair in replayed.context.entries.windows(2) {
            assert_eq!(pair[1].supersedes, Some(pair[0].entry_id));
        }

        // A new write from a checkpoint keeps the old prefix exactly as served.
        let mut upgraded = CoreAgentDrive::from_replayed(id, legacy);
        assert_eq!(entry_ids(&upgraded), (4..=9).collect::<Vec<_>>());
        upsert(
            &mut upgraded,
            TEST_CATALOG_KEY,
            catalog_input(BlobRef::from_bytes(b"new")),
            30,
        );
        assert_eq!(entry_ids(&upgraded), (4..=10).collect::<Vec<_>>());
    }

    #[test]
    fn remove_context_clears_every_catalog_version_under_the_key() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);
        upsert(
            &mut drive,
            "bot:directory",
            client_catalog_input("Bot directory", BlobRef::from_bytes(b"a")),
            20,
        );
        upsert(
            &mut drive,
            "bot:directory",
            client_catalog_input("Bot directory", BlobRef::from_bytes(b"b")),
            21,
        );
        assert_eq!(drive.state().context.entries.len(), 2);
        let action = drive
            .admit_command(
                CoreAgentCommand::RemoveContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("bot:directory"),
                },
                22,
            )
            .expect("remove");
        commit_action(&mut drive, action);
        assert!(drive.state().context.entries.is_empty());
    }

    #[test]
    fn keyed_non_catalog_upsert_replaces_the_earlier_entry_and_goes_last() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);
        upsert(
            &mut drive,
            "client.native",
            provider_opaque_input(BlobRef::from_bytes(b"a")),
            20,
        );
        upsert(
            &mut drive,
            "client.other",
            provider_opaque_input(BlobRef::from_bytes(b"other")),
            21,
        );
        upsert(
            &mut drive,
            "client.native",
            provider_opaque_input(BlobRef::from_bytes(b"b")),
            22,
        );
        assert_eq!(entry_ids(&drive), vec![2, 3]);
        let state = drive.state();
        assert_eq!(
            state.context.entries[1].content.content_ref,
            BlobRef::from_bytes(b"b")
        );
        assert_eq!(state.context.entries[1].supersedes, None);
    }

    #[test]
    fn a_keyed_upsert_changing_a_catalog_to_another_kind_replaces_every_version() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);
        for (at, body) in [(20, &b"v1"[..]), (21, &b"v2"[..])] {
            upsert(
                &mut drive,
                TEST_CATALOG_KEY,
                catalog_input(BlobRef::from_bytes(body)),
                at,
            );
        }
        upsert(
            &mut drive,
            TEST_CATALOG_KEY,
            provider_opaque_input(BlobRef::from_bytes(b"not a catalog")),
            22,
        );
        let state = drive.state();
        assert_eq!(state.context.entries.len(), 1);
        assert_eq!(
            state.context.entries[0].content.content_ref,
            BlobRef::from_bytes(b"not a catalog")
        );
    }

    #[test]
    fn catalog_is_context_only_and_needs_a_title() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);
        let input = client_catalog_input("Bot directory", BlobRef::from_bytes(b"a"));

        drive
            .admit_command(
                request_run_command(None, vec![input.clone()], run_config()),
                20,
            )
            .expect_err("a catalog is not run input");
        drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("bot:directory"),
                    entry: client_catalog_input("   ", BlobRef::from_bytes(b"a")),
                },
                22,
            )
            .expect_err("a catalog needs a title");

        upsert(&mut drive, "bot:directory", input, 23);
        assert!(matches!(
            drive.state().context.entries[0].kind,
            ContextEntryKind::Catalog { ref title } if title == "Bot directory"
        ));
    }

    #[test]
    fn planned_context_includes_catalogs_at_their_positions() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);
        let catalog = ContextEntryInput {
            kind: ContextEntryKind::Catalog {
                title: "Agents".to_owned(),
            },
            content: crate::ContentRef {
                content_ref: BlobRef::from_bytes(b"agents"),
                media_type: Some("application/json".to_owned()),
                provider_kind: None,
            },
            preview: Some("Sub-agent catalog".to_owned()),
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        };
        upsert(&mut drive, "agents.menu", catalog, 20);
        upsert(
            &mut drive,
            "client.native",
            provider_opaque_input(BlobRef::from_bytes(b"hello")),
            21,
        );
        let planned = crate::core::components::context::planned_context_entry_ids(drive.state());
        assert_eq!(
            planned.iter().map(|id| id.as_u64()).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn standalone_compaction_prunes_superseded_catalogs_and_keeps_the_current_one() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        open_session_with_config(&mut drive, standalone_compaction_config(None, Some(256)));
        upsert(
            &mut drive,
            TEST_CATALOG_KEY,
            catalog_input(BlobRef::from_bytes(b"v1")),
            20,
        );
        upsert(
            &mut drive,
            "client.native",
            provider_opaque_input(BlobRef::from_bytes(b"native")),
            21,
        );
        for version in 2..=9 {
            upsert(
                &mut drive,
                TEST_CATALOG_KEY,
                catalog_input(BlobRef::from_bytes(&[version])),
                20 + u64::from(version),
            );
        }
        assert_eq!(entry_ids(&drive), (1..=10).collect::<Vec<_>>());

        let request_compaction = drive
            .admit_command(CoreAgentCommand::CompactContext, 30)
            .expect("manual compaction");
        commit_action(&mut drive, request_compaction);
        let CoreAgentAction::CompactContext { request } =
            drive.next_action(31, 64).expect("compact action")
        else {
            panic!("expected compact action");
        };
        // Current configuration accompanies the covered prefix but is retained.
        assert_eq!(
            request
                .request
                .context
                .entry_ids()
                .iter()
                .map(|id| id.as_u64())
                .collect::<Vec<_>>(),
            (1..=10).collect::<Vec<_>>()
        );
        assert_eq!(
            request
                .request
                .covered_entry_ids
                .iter()
                .map(|id| id.as_u64())
                .collect::<Vec<_>>(),
            (1..=9).collect::<Vec<_>>()
        );

        let completed = drive
            .resume_context_compaction(
                ContextCompactionResult {
                    usage: None,
                    calls: 0,
                    session_id: request.session_id,
                    context_revision: request.request.context.context_revision,
                    status: ContextCompactionStatus::Succeeded,
                    failure_ref: None,
                    context_entries: vec![openai_compaction_input(BlobRef::from_bytes(
                        br#"{"type":"compaction","encrypted_content":"opaque"}"#,
                    ))],
                },
                32,
            )
            .expect("resume compaction");
        commit_action(&mut drive, completed);
        assert!(matches!(
            drive.next_action(33, 64).unwrap(),
            CoreAgentAction::Idle
        ));

        // The current catalog and the new compaction item remain.
        let ids = entry_ids(&drive);
        assert_eq!(ids, vec![10, 11]);
        assert!(matches!(
            drive.state().context.entries[0].kind,
            ContextEntryKind::Catalog { .. }
        ));
    }

    #[test]
    fn stale_context_revision_rejects_all_direct_edits_with_structured_details() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        let key = ContextEntryKey::new("client.native");
        let input = provider_opaque_input(BlobRef::from_bytes(b"native"));

        let action = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: key.clone(),
                    entry: input.clone(),
                },
                20,
            )
            .expect("initial context edit");
        commit_action(&mut drive, action);
        assert_eq!(drive.state().context.revision, 1);

        let replacement = std::collections::BTreeMap::from([(key.clone(), input.clone())]);
        let commands = [
            CoreAgentCommand::UpsertContext {
                expected_revision: Some(0),
                key: key.clone(),
                entry: input,
            },
            CoreAgentCommand::ReplaceContextPrefix {
                expected_revision: Some(0),
                key_prefix: ContextEntryKey::new("client"),
                entries: replacement,
            },
            CoreAgentCommand::RemoveContext {
                expected_revision: Some(0),
                key,
            },
        ];

        for command in commands {
            let error = drive
                .admit_command(command, 30)
                .expect_err("stale context edit must be rejected");
            let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error
            else {
                panic!("expected rejected command");
            };
            assert_eq!(rejection.kind, CommandRejectionKind::RevisionConflict);
            assert_eq!(
                rejection.details,
                Some(CommandRejectionDetails::ContextRevisionConflict {
                    expected: 0,
                    actual: 1,
                })
            );
        }

        assert_eq!(drive.state().context.revision, 1);
        assert_eq!(drive.state().context.entries.len(), 1);
    }

    #[test]
    fn upsert_context_rejects_reserved_run_key_prefix() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);

        let error = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("run.1.input.0"),
                    entry: message_input(ContextMessageRole::User, BlobRef::from_bytes(b"bad")),
                },
                20,
            )
            .expect_err("reserved run context key must be rejected");

        let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error else {
            panic!("expected rejected command");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
        assert!(rejection.message.contains("reserved internal prefix"));
    }

    #[test]
    fn remove_context_rejects_reserved_run_key_prefix() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);

        let error = drive
            .admit_command(
                CoreAgentCommand::RemoveContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("run.1.input.0"),
                },
                20,
            )
            .expect_err("reserved run context key must be rejected");

        let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error else {
            panic!("expected rejected command");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
        assert!(rejection.message.contains("reserved internal prefix"));
    }

    #[test]
    fn upsert_context_accepts_instruction_entry_with_instruction_key() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        let key = ContextEntryKey::new("instructions.100.base");

        let action = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: key.clone(),
                    entry: instruction_input(BlobRef::from_bytes(b"base instructions")),
                },
                20,
            )
            .expect("instruction context edit");
        commit_action(&mut drive, action);

        assert_eq!(drive.state().context.entries.len(), 1);
        let entry = &drive.state().context.entries[0];
        assert_eq!(entry.key.as_ref(), Some(&key));
        assert!(matches!(entry.kind, ContextEntryKind::Instructions));
    }

    #[test]
    fn replace_context_prefix_syncs_instruction_entries() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);

        for (key, content) in [
            ("instructions.000.default", b"default".as_slice()),
            ("instructions.100.prompts.old", b"old prompt".as_slice()),
            ("instructions.100.promptsettings", b"adjacent".as_slice()),
            ("instructions.200.other", b"other".as_slice()),
        ] {
            let action = drive
                .admit_command(
                    CoreAgentCommand::UpsertContext {
                        expected_revision: None,
                        key: ContextEntryKey::new(key),
                        entry: instruction_input(BlobRef::from_bytes(content)),
                    },
                    20,
                )
                .expect("instruction context edit");
            commit_action(&mut drive, action);
        }

        let first_ref = BlobRef::from_bytes(b"first prompt");
        let second_ref = BlobRef::from_bytes(b"second prompt");
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            ContextEntryKey::new("instructions.100.prompts.0000.base"),
            instruction_input(first_ref.clone()),
        );
        entries.insert(
            ContextEntryKey::new("instructions.100.prompts.0001.style"),
            instruction_input(second_ref.clone()),
        );
        let before_revision = drive.state().context.revision;

        let action = drive
            .admit_command(
                CoreAgentCommand::ReplaceContextPrefix {
                    expected_revision: None,
                    key_prefix: ContextEntryKey::new("instructions.100.prompts"),
                    entries,
                },
                20,
            )
            .expect("replace prompt prefix");
        let events = commit_action(&mut drive, action);

        assert_eq!(events.len(), 1);
        assert_eq!(drive.state().context.revision, before_revision + 1);
        let keys = drive
            .state()
            .context
            .entries
            .iter()
            .filter_map(|entry| entry.key.as_ref().map(|key| key.as_str().to_owned()))
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec![
                "instructions.000.default",
                "instructions.100.promptsettings",
                "instructions.200.other",
                "instructions.100.prompts.0000.base",
                "instructions.100.prompts.0001.style"
            ]
        );
        assert!(drive.state().context.entries.iter().all(|entry| {
            entry
                .key
                .as_ref()
                .is_none_or(|key| key.as_str() != "instructions.100.prompts.old")
        }));
    }

    #[test]
    fn replace_context_prefix_rejects_entries_outside_prefix() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            ContextEntryKey::new("instructions.200.other"),
            instruction_input(BlobRef::from_bytes(b"other")),
        );

        let error = drive
            .admit_command(
                CoreAgentCommand::ReplaceContextPrefix {
                    expected_revision: None,
                    key_prefix: ContextEntryKey::new("instructions.100.prompts"),
                    entries,
                },
                20,
            )
            .expect_err("entry outside prefix must be rejected");

        let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error else {
            panic!("expected rejected command");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
        assert!(rejection.message.contains("outside prefix"));
    }

    #[test]
    fn upsert_context_rejects_instruction_entry_without_instruction_key() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);

        let error = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("client.instructions"),
                    entry: instruction_input(BlobRef::from_bytes(b"base instructions")),
                },
                20,
            )
            .expect_err("instruction context edit must use instruction key");

        let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error else {
            panic!("expected rejected command");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
        assert!(
            rejection
                .message
                .contains("instruction context entry requires")
        );
    }

    #[test]
    fn upsert_context_accepts_user_message_entry_and_dedupes_replays() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        let content_ref = BlobRef::from_bytes(b"persistent user message");

        let action = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("channel.room.batch-1"),
                    entry: message_input(ContextMessageRole::User, content_ref.clone()),
                },
                20,
            )
            .expect("user-message context edit must be accepted");
        commit_action(&mut drive, action);

        assert_eq!(drive.state().context.entries.len(), 1);
        let entry = &drive.state().context.entries[0];
        assert_eq!(
            entry.kind,
            ContextEntryKind::Message {
                role: ContextMessageRole::User,
            }
        );
        assert_eq!(entry.content.content_ref, content_ref);
        assert_eq!(entry.source, ContextEntrySource::ContextEdit);
        let revision = drive.state().context.revision;

        let replay = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("channel.room.batch-1"),
                    entry: message_input(ContextMessageRole::User, content_ref),
                },
                30,
            )
            .expect("identical upsert replay must be admitted as a no-op");
        assert!(
            !matches!(replay, CoreAgentAction::AppendEvents { .. }),
            "identical upsert replay must produce no events, got {replay:?}"
        );
        assert_eq!(drive.state().context.entries.len(), 1);
        assert_eq!(drive.state().context.revision, revision);
    }

    #[test]
    fn upsert_context_rejects_assistant_message_entry() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);

        let error = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("client.message"),
                    entry: message_input(
                        ContextMessageRole::Assistant,
                        BlobRef::from_bytes(b"forged assistant message"),
                    ),
                },
                20,
            )
            .expect_err("assistant-message context edit must be rejected");

        let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error else {
            panic!("expected rejected command");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
        assert!(rejection.message.contains("context edit cannot supply"));
        assert!(drive.state().context.entries.is_empty());
    }

    #[test]
    fn planned_context_includes_instruction_entries_first_by_key() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        let second_ref = BlobRef::from_bytes(b"second instructions");
        let first_ref = BlobRef::from_bytes(b"first instructions");
        let input_ref = BlobRef::from_bytes(b"user input");

        for (key, content_ref) in [
            ("instructions.200.second", second_ref.clone()),
            ("instructions.100.first", first_ref.clone()),
        ] {
            let action = drive
                .admit_command(
                    CoreAgentCommand::UpsertContext {
                        expected_revision: None,
                        key: ContextEntryKey::new(key),
                        entry: instruction_input(content_ref),
                    },
                    20,
                )
                .expect("instruction context edit");
            commit_action(&mut drive, action);
        }
        request_run(&mut drive, input_ref.clone());

        let request = drive_until_generate(&mut drive);
        let items = openai_items(&request);

        assert_eq!(items.len(), 3);
        assert!(matches!(items[0].kind, ContextEntryKind::Instructions));
        assert_eq!(items[0].content.content_ref, first_ref);
        assert!(matches!(items[1].kind, ContextEntryKind::Instructions));
        assert_eq!(items[1].content.content_ref, second_ref);
        assert!(matches!(
            items[2].kind,
            ContextEntryKind::Message {
                role: ContextMessageRole::User
            }
        ));
        assert_eq!(items[2].content.content_ref, input_ref);
    }

    #[test]
    fn queued_run_input_does_not_enter_context_until_run_starts() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);

        request_run(&mut drive, BlobRef::from_bytes(b"input"));

        assert_eq!(drive.state().runs.queued.len(), 1);
        assert!(drive.state().runs.active.is_none());
        assert!(drive.state().context.entries.is_empty());
        assert_eq!(drive.state().context.revision, 0);
    }

    #[test]
    fn run_input_materializes_once_before_turn_planning() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));

        let start_run = drive.next_action(21, 64).expect("start run");
        commit_action(&mut drive, start_run);
        let active_run = drive.state().runs.active.as_ref().expect("active run");
        assert!(active_run.input_entry_ids.is_empty());
        assert!(drive.state().context.entries.is_empty());

        let materialize_input = drive.next_action(22, 64).expect("materialize input");
        let entries = commit_action(&mut drive, materialize_input);
        let CoreAgentEvent::Context(ContextEvent::EntriesApplied {
            entries: applied, ..
        }) = &entries[0].event
        else {
            panic!("expected context entries");
        };
        assert_eq!(applied.len(), 1);
        assert!(matches!(
            applied[0].source,
            ContextEntrySource::RunInput { input_index: 0, .. }
        ));

        let active_run = drive.state().runs.active.as_ref().expect("active run");
        assert_eq!(active_run.input_entry_ids, vec![applied[0].entry_id]);
        assert_eq!(active_run.input_consumed_by_turn_id, None);
        assert_eq!(drive.state().context.entries.len(), 1);

        let start_turn = drive.next_action(23, 64).expect("start turn");
        let entries = commit_action(&mut drive, start_turn);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::Turn(TurnEvent::Started { .. })
        ));
        assert_eq!(drive.state().context.entries.len(), 1);
    }

    #[test]
    fn unconsumed_run_input_context_cannot_be_removed() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let start_run = drive.next_action(21, 64).expect("start run");
        commit_action(&mut drive, start_run);
        let materialize_input = drive.next_action(22, 64).expect("materialize input");
        commit_action(&mut drive, materialize_input);

        let entry_id = drive
            .state()
            .runs
            .active
            .as_ref()
            .expect("active run")
            .input_entry_ids[0];
        let base_revision = drive.state().context.revision;
        let error = commit_core_event_result(
            &mut drive,
            CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                base_revision,
                entry_ids: vec![entry_id],
                reason: ContextRemovalReason::ProviderCompacted,
            }),
            30,
        )
        .expect_err("unconsumed run input removal must fail");

        assert!(matches!(error, CoreAgentDriveError::Domain(_)));
        assert_eq!(drive.state().context.entries.len(), 1);
    }

    #[test]
    fn consumed_run_input_context_can_be_removed() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let request = drive_until_generate(&mut drive);

        let active_run = drive.state().runs.active.as_ref().expect("active run");
        let entry_id = active_run.input_entry_ids[0];
        assert_eq!(active_run.input_consumed_by_turn_id, Some(request.turn_id));

        let base_revision = drive.state().context.revision;
        commit_core_event_result(
            &mut drive,
            CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                base_revision,
                entry_ids: vec![entry_id],
                reason: ContextRemovalReason::ProviderCompacted,
            }),
            30,
        )
        .expect("consumed run input removal");

        assert!(drive.state().context.entries.is_empty());
    }

    #[test]
    fn provider_compaction_prunes_superseded_entries_after_compaction_item() {
        for provider_kind in [
            OPENAI_RESPONSES_COMPACTION_PROVIDER_KIND,
            crate::ANTHROPIC_MESSAGES_COMPACTION_PROVIDER_KIND,
        ] {
            let session_id = SessionId::new("session-a");
            let mut drive =
                CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
            let mut session_config = config();
            if provider_kind == crate::ANTHROPIC_MESSAGES_COMPACTION_PROVIDER_KIND {
                session_config.model = crate::ModelSelection {
                    api_kind: crate::ProviderApiKind::AnthropicMessages,
                    provider_id: "anthropic".to_owned(),
                    model: "claude-opus-5".to_owned(),
                };
            }
            session_config.context.compaction = Some(crate::CompactionPolicy::ProviderTriggered {
                compact_threshold_tokens: None,
            });
            open_session_with_config(&mut drive, session_config);
            request_run(&mut drive, BlobRef::from_bytes(b"input before compaction"));
            let llm_request = drive_until_generate(&mut drive);
            let consumed_input_entry_id = drive
                .state()
                .runs
                .active
                .as_ref()
                .expect("active run")
                .input_entry_ids[0];

            let checkpoint = serde_json::to_vec(drive.state()).unwrap();
            let mut compacted = openai_compaction_input(BlobRef::from_bytes(
                br#"{"type":"compaction","content":"summary"}"#,
            ));
            compacted.content.provider_kind = Some(provider_kind.to_owned());
            let resumed = drive
                .resume_generation(
                    LlmGenerationResult {
                        run_id: llm_request.run_id,
                        turn_id: llm_request.turn_id,
                        status: LlmGenerationStatus::Succeeded,
                        failure_ref: None,
                        rejected_entry_ids: Vec::new(),
                        context_entries: vec![
                            compacted,
                            message_input(
                                ContextMessageRole::Assistant,
                                BlobRef::from_bytes(b"assistant after compaction"),
                            ),
                        ],
                        facts: LlmGenerationFacts {
                            duration_ms: None,
                            provider_response_id: Some("resp-1".to_owned()),
                            finish: LlmFinish::Stop,
                            usage: None,
                            tool_calls: Vec::new(),
                            approval_requests: Vec::new(),
                            context_token_estimate: None,
                        },
                    },
                    30,
                )
                .expect("resume generation");
            let mut replay_events = commit_action(&mut drive, resumed);

            let complete_run = drive.next_action(31, 64).expect("complete run");
            replay_events.extend(commit_action(&mut drive, complete_run));

            let prune = drive
                .next_action(32, 64)
                .expect("provider compaction prune");
            let entries = commit_action(&mut drive, prune);
            let CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                entry_ids, reason, ..
            }) = &entries[0].event
            else {
                panic!("expected context removal");
            };
            assert_eq!(entry_ids, &vec![consumed_input_entry_id]);
            assert_eq!(reason, &ContextRemovalReason::ProviderCompacted);

            replay_events.extend(entries);
            let mut replayed = CoreAgentDrive::from_replayed(
                session_id,
                serde_json::from_slice(&checkpoint).unwrap(),
            );
            replayed
                .resume_appended(
                    replay_events
                        .iter()
                        .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                        .collect(),
                )
                .unwrap();
            assert_eq!(replayed.state(), drive.state());

            let retained = &drive.state().context.entries;
            assert_eq!(retained.len(), 2);
            assert!(matches!(retained[0].kind, ContextEntryKind::ProviderOpaque));
            assert_eq!(
                retained[0].content.provider_kind.as_deref(),
                Some(provider_kind)
            );
            assert!(matches!(
                retained[1].kind,
                ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant
                }
            ));
        }
    }

    #[test]
    fn manual_standalone_compaction_emits_provider_request_and_prunes_replaced_entries() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        open_session_with_config(&mut drive, standalone_compaction_config(None, Some(256)));
        let context_ref = BlobRef::from_bytes(b"native context");
        let upsert = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("client.native"),
                    entry: provider_opaque_input(context_ref.clone()),
                },
                20,
            )
            .expect("context edit");
        commit_action(&mut drive, upsert);
        let original_entry_id = drive.state().context.entries[0].entry_id;

        let request_compaction = drive
            .admit_command(CoreAgentCommand::CompactContext, 30)
            .expect("manual compaction");
        let requested_entries = commit_action(&mut drive, request_compaction);
        let CoreAgentEvent::Context(ContextEvent::CompactionRequested { trigger, .. }) =
            &requested_entries[0].event
        else {
            panic!("expected compaction request");
        };
        assert_eq!(trigger, &ContextCompactionTrigger::Manual);

        let CoreAgentAction::CompactContext { request } =
            drive.next_action(31, 64).expect("compact action")
        else {
            panic!("expected compact action");
        };
        assert_eq!(request.session_id, session_id);
        let compaction_task = &request.request;
        assert_eq!(compaction_task.target_tokens, Some(256));
        assert_eq!(compaction_task.context.entry_ids(), vec![original_entry_id]);
        assert_eq!(compaction_task.context.context_revision, 2);

        let completed = drive
            .resume_context_compaction(
                ContextCompactionResult {
                    usage: None,
                    calls: 0,
                    session_id: request.session_id,
                    context_revision: compaction_task.context.context_revision,
                    status: ContextCompactionStatus::Succeeded,
                    failure_ref: None,
                    context_entries: vec![openai_compaction_input(BlobRef::from_bytes(
                        br#"{"type":"compaction","encrypted_content":"opaque"}"#,
                    ))],
                },
                32,
            )
            .expect("resume compaction");
        let completed_entries = commit_action(&mut drive, completed);
        assert!(matches!(
            completed_entries[1].event,
            CoreAgentEvent::Context(ContextEvent::EntriesApplied { .. })
        ));
        assert!(matches!(
            completed_entries[2].event,
            CoreAgentEvent::Context(ContextEvent::CompactionFinished {
                status: ContextCompactionStatus::Succeeded,
                ..
            })
        ));
        assert!(!drive.state().context.compaction.is_pending());

        assert!(matches!(
            drive.next_action(33, 64).unwrap(),
            CoreAgentAction::Idle
        ));
        let CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
            entry_ids, reason, ..
        }) = &completed_entries[0].event
        else {
            panic!("expected provider compaction prune");
        };
        assert_eq!(entry_ids, &vec![original_entry_id]);
        assert_eq!(reason, &ContextRemovalReason::ProviderCompacted);
        assert_eq!(drive.state().context.entries.len(), 1);
        assert_eq!(
            drive.state().context.entries[0]
                .content
                .provider_kind
                .as_deref(),
            Some(OPENAI_RESPONSES_COMPACTION_PROVIDER_KIND)
        );
    }

    #[test]
    fn skill_reads_and_inserted_text_are_compacted_normally_and_replay() {
        let session_id = SessionId::new("skill-read-compaction");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        open_session_with_config(&mut drive, standalone_compaction_config(None, Some(256)));
        upsert(
            &mut drive,
            "instructions.required",
            instruction_input(BlobRef::from_bytes(b"Required guidance")),
            12,
        );
        upsert(
            &mut drive,
            TEST_CATALOG_KEY,
            catalog_input(BlobRef::from_bytes(b"Skill menu")),
            13,
        );
        install_test_tool(&mut drive, "vfs.read_file");
        let inserted_ref =
            BlobRef::from_bytes(b"# Review\nRead the release notes before reviewing.");
        request_run(&mut drive, inserted_ref.clone());
        let request = drive_until_generate(&mut drive);
        let batch = drive_until_tool_batch_request_with_calls(
            &mut drive,
            request,
            vec![ObservedToolCall {
                call_id: crate::ToolCallId::new("read-skill"),
                target: Some(ToolId::new("vfs.read_file").into()),
                tool_name: ToolName::new("vfs_read_file"),
                provider_kind: None,
                arguments_ref: BlobRef::from_bytes(br#"{"path":"/skills/review/SKILL.md"}"#),
                native_call_ref: None,
            }],
        );
        let read_ref = BlobRef::from_bytes(b"# Review\nCheck the rollback plan.");
        let mut result = completed_tool_result(&batch);
        result.results[0].output_ref = Some(read_ref.clone());
        result.results[0].model_visible_context_entries =
            vec![ToolInvocationResult::tool_result_context_entry(
                &batch.calls[0].call_id,
                ToolCallStatus::Succeeded,
                read_ref.clone(),
            )];
        result.results[0].effects.clear();
        let action = drive
            .resume_tool_batch_outcome(ToolBatchOutcome::completed(result), 120)
            .unwrap();
        commit_action(&mut drive, action);
        let request = drive_until_generate(&mut drive);
        let action = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: request.run_id,
                    turn_id: request.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: None,
                    rejected_entry_ids: Vec::new(),
                    context_entries: vec![message_input(
                        ContextMessageRole::Assistant,
                        BlobRef::from_bytes(b"Reviewed."),
                    )],
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: None,
                        finish: LlmFinish::Stop,
                        usage: None,
                        tool_calls: vec![],
                        approval_requests: vec![],
                        context_token_estimate: None,
                    },
                },
                130,
            )
            .unwrap();
        commit_action(&mut drive, action);
        for now in 131..160 {
            let action = drive.next_action(now, 64).unwrap();
            if matches!(action, CoreAgentAction::Idle) {
                break;
            }
            commit_action(&mut drive, action);
        }
        assert!(drive.state().runs.active.is_none());
        let checkpoint = serde_json::to_vec(drive.state()).unwrap();
        let action = drive
            .admit_command(CoreAgentCommand::CompactContext, 160)
            .unwrap();
        let mut events = commit_action(&mut drive, action);
        let CoreAgentAction::CompactContext { request } = drive.next_action(161, 64).unwrap()
        else {
            panic!("expected ordinary compaction");
        };
        let entries = &request.request.context.entries;
        assert!(
            entries
                .iter()
                .any(|entry| entry.content.content_ref == inserted_ref)
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.content.content_ref == read_ref
                    && matches!(entry.kind, ContextEntryKind::ToolResult { .. }))
        );
        assert!(
            entries
                .iter()
                .filter(|entry| request.request.covered_entry_ids.contains(&entry.entry_id))
                .all(|entry| !matches!(
                    entry.kind,
                    ContextEntryKind::Catalog { .. } | ContextEntryKind::Instructions
                ))
        );
        let action = drive
            .resume_context_compaction(
                ContextCompactionResult {
                    usage: None,
                    calls: 0,
                    session_id: request.session_id,
                    context_revision: request.request.context.context_revision,
                    status: ContextCompactionStatus::Succeeded,
                    failure_ref: None,
                    context_entries: vec![openai_compaction_input(BlobRef::from_bytes(
                        br#"{"type":"compaction","encrypted_content":"summary"}"#,
                    ))],
                },
                162,
            )
            .unwrap();
        events.extend(commit_action(&mut drive, action));
        assert!(matches!(
            drive.next_action(163, 64).unwrap(),
            CoreAgentAction::Idle
        ));
        assert!(drive.state().context.entries.len() >= 3);
        assert!(
            drive
                .state()
                .context
                .entries
                .iter()
                .all(|entry| entry.content.content_ref != read_ref
                    && entry.content.content_ref != inserted_ref)
        );
        let mut replayed =
            CoreAgentDrive::from_replayed(session_id, serde_json::from_slice(&checkpoint).unwrap());
        replayed
            .resume_appended(
                events
                    .iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .unwrap();
        assert_eq!(replayed.state(), drive.state());
    }

    #[test]
    fn compaction_keeps_recent_tool_exchanges_byte_for_byte_and_renders_summary_first() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("tail"), CoreAgentState::new());
        open_session(&mut drive);
        let mut inputs = Vec::new();
        for turn in 1..=3 {
            let mut call = message_input(
                ContextMessageRole::Assistant,
                BlobRef::from_bytes(format!("native call {turn}").as_bytes()),
            );
            call.kind = ContextEntryKind::ToolCall {
                call_id: crate::ToolCallId::new(format!("call-{turn}")),
                name: ToolName::new("tool"),
            };
            inputs.push((
                None,
                ContextEntrySource::AssistantOutput {
                    run_id: RunId::new(99),
                    turn_id: crate::TurnId::new(turn),
                },
                call,
            ));
            let mut result = message_input(
                ContextMessageRole::User,
                BlobRef::from_bytes(format!("native result {turn}").as_bytes()),
            );
            result.kind = ContextEntryKind::ToolResult {
                call_id: crate::ToolCallId::new(format!("call-{turn}")),
                is_error: false,
            };
            inputs.push((
                None,
                ContextEntrySource::Tool {
                    run_id: RunId::new(99),
                    turn_id: crate::TurnId::new(turn),
                    batch_id: Some(crate::ToolBatchId::new(turn)),
                },
                result,
            ));
        }
        let entries = context_entries_from_inputs(drive.state(), inputs).unwrap();
        commit_core_event_result(
            &mut drive,
            CoreAgentEvent::Context(ContextEvent::entries_applied(0, entries)),
            12,
        )
        .unwrap();
        request_run(&mut drive, BlobRef::from_bytes(b"current work"));
        let generation = drive_until_generate(&mut drive);
        let action = drive
            .resume_generation(overflow_result(&generation), 80)
            .unwrap();
        commit_action(&mut drive, action);
        let compact = loop {
            let action = drive.next_action(81, 64).unwrap();
            if let CoreAgentAction::CompactContext { request } = action {
                break request;
            }
            commit_action(&mut drive, action);
        };
        assert_eq!(
            compact
                .request
                .covered_entry_ids
                .iter()
                .map(|id| id.as_u64())
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        let tail = drive.state().context.entries[2..].to_vec();
        let action = drive
            .resume_context_compaction(
                ContextCompactionResult {
                    session_id: compact.session_id,
                    context_revision: compact.request.context.context_revision,
                    status: ContextCompactionStatus::Succeeded,
                    context_entries: vec![message_input(
                        ContextMessageRole::User,
                        BlobRef::from_bytes(b"summary"),
                    )],
                    failure_ref: None,
                    usage: None,
                    calls: 1,
                },
                82,
            )
            .unwrap();
        commit_action(&mut drive, action);
        let generation = drive_until_generate(&mut drive);
        assert_eq!(
            generation.request.context.entries[0].content.content_ref,
            BlobRef::from_bytes(b"summary")
        );
        assert_eq!(generation.request.context.entries[1..], tail);
        assert_eq!(
            drive
                .state()
                .runs
                .active
                .as_ref()
                .unwrap()
                .tool_batches
                .len(),
            0,
            "compaction must not execute tools"
        );
    }

    fn overflow_result(request: &LlmGenerationRequest) -> LlmGenerationResult {
        LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Rejected,
            failure_ref: Some(BlobRef::from_bytes(b"provider context length exceeded")),
            rejected_entry_ids: Vec::new(),
            context_entries: vec![],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: None,
                finish: LlmFinish::ContextLimit,
                usage: None,
                tool_calls: vec![],
                approval_requests: vec![],
                context_token_estimate: None,
            },
        }
    }

    #[test]
    fn a_declared_limit_covers_the_documents_model_and_no_other() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("capacity"), CoreAgentState::new());
        let mut config = config();
        config.context.input_limit_tokens = Some(100_000);
        open_session_with_config(&mut drive, config);
        assert_eq!(
            crate::compaction_input_limit_tokens(drive.state()),
            Some(100_000)
        );
        let mut override_config = run_config();
        override_config.model_override = Some(ModelSelection {
            model: "another-model".into(),
            ..drive
                .state()
                .lifecycle
                .config
                .as_ref()
                .unwrap()
                .model
                .clone()
        });
        let action = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    override_config,
                ),
                20,
            )
            .unwrap();
        commit_action(&mut drive, action);
        let request = drive_until_generate(&mut drive);
        assert_eq!(crate::compaction_input_limit_tokens(drive.state()), None);
        assert_eq!(request.request.model.model, "another-model");
    }

    fn run_with_capacity(
        submission_id: Option<&str>,
        input_limit_tokens: Option<u32>,
    ) -> CoreAgentCommand {
        CoreAgentCommand::RequestRun(RunRequestCommand {
            requested_by: None,
            notify_on_terminal: Vec::new(),
            submission_id: submission_id.map(crate::SubmissionId::new),
            source: RunRequestSource::Input {
                input: user_input(BlobRef::from_bytes(b"input")),
            },
            run_config: run_config(),
            model_facts: crate::RunModelFacts {
                input_limit_tokens,
                ..Default::default()
            },
        })
    }

    /// Capacity belongs to the run, so no change to the document can take it away.
    /// A session whose document was replaced right after it opened, as a bot's profile
    /// is, compacts proactively from its first run.
    #[test]
    fn a_run_compacts_on_the_capacity_resolved_for_it() {
        let open_config = standalone_compaction_config(None, None);
        let mut logged = LoggedDrive::open(open_config.clone(), &["search"]);
        let mut replaced = open_config;
        replaced.limits.max_turns = Some(50);
        logged.admit(CoreAgentCommand::ReplaceSessionConfig {
            expected_revision: None,
            config: replaced,
        });
        assert_eq!(
            crate::compaction_input_limit_tokens(logged.drive.state()),
            None
        );

        let accepted = logged.admit(run_with_capacity(None, Some(1_000)));
        assert!(matches!(
            &accepted[0].event,
            CoreAgentEvent::Run(RunEvent::Accepted(run)) if run.model_facts.input_limit_tokens == Some(1_000)
        ));
        logged.until_generate();
        assert_eq!(
            crate::compaction_input_limit_tokens(logged.drive.state()),
            Some(1_000)
        );

        counted_tool_turn(&mut logged, 900);
        until_compaction(&mut logged);
        assert_eq!(
            logged
                .drive
                .state()
                .context
                .last_generation
                .as_ref()
                .and_then(|generation| generation.input_limit_tokens),
            Some(1_000),
            "what idle manual compaction reads afterwards"
        );
        logged.assert_replays(|_| {});
    }

    fn run_with_facts(
        input: Vec<ContextEntryInput>,
        model_facts: crate::RunModelFacts,
    ) -> CoreAgentCommand {
        CoreAgentCommand::RequestRun(RunRequestCommand {
            requested_by: None,
            notify_on_terminal: Vec::new(),
            submission_id: None,
            source: RunRequestSource::Input { input },
            run_config: run_config(),
            model_facts,
        })
    }

    fn input_types(types: &[crate::ModelInputType]) -> Option<BTreeSet<crate::ModelInputType>> {
        Some(types.iter().copied().collect())
    }

    fn media_input(media_type: &str) -> ContextEntryInput {
        ContextEntryInput {
            content: crate::ContentRef {
                content_ref: BlobRef::from_bytes(media_type.as_bytes()),
                media_type: Some(media_type.to_owned()),
                provider_kind: None,
            },
            ..message_input(ContextMessageRole::User, BlobRef::from_bytes(b"media"))
        }
    }

    fn standalone(
        compact_threshold_tokens: Option<u32>,
        target_tokens: Option<u32>,
    ) -> CompactionPolicy {
        CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens,
            target_tokens,
        }
    }

    fn compaction_source(drive: &CoreAgentDrive) -> crate::CompactionModeSource {
        crate::effective_compaction_policy(drive.state())
            .expect("an open session has a policy")
            .source
    }

    /// An omitted policy is not written into the session: what applies is resolved for
    /// each run, and with nothing else it is standalone compaction.
    #[test]
    fn omitted_compaction_stays_unset_and_applies_standalone() {
        for api_kind in [
            ProviderApiKind::OpenAiResponses,
            ProviderApiKind::AnthropicMessages,
            ProviderApiKind::OpenAiCompletions,
        ] {
            let mut config = config();
            config.model.api_kind = api_kind;
            let mut logged = LoggedDrive::open(config, &["search"]);
            let state = logged.drive.state();
            assert_eq!(
                state.lifecycle.config.as_ref().unwrap().context.compaction,
                None
            );
            assert_eq!(
                crate::effective_compaction_policy(state),
                Some(crate::EffectiveCompaction {
                    policy: standalone(None, None),
                    source: crate::CompactionModeSource::Engine,
                })
            );
            logged.admit(run_with_capacity(None, Some(1_000)));
            let request = logged.until_generate();
            assert_eq!(request.request.compaction, Some(standalone(None, None)));
            logged.resume(tool_call_turn(
                &request,
                LlmFinish::ToolCalls,
                vec![observed_call("call-1", "search")],
            ));
            let batch = logged.until_tools();
            let action = logged
                .drive
                .resume_tool_batch(completed_tool_result(&batch), 80)
                .expect("batch");
            logged.commit(action);
            counted_tool_turn(&mut logged, 900);
            until_compaction(&mut logged);
            logged.assert_replays(|_| {});
        }
    }

    /// A session opened when an omitted policy was written in as standalone keeps it:
    /// a document that still omits it changes nothing, so replaying that replacement
    /// stays a no-op.
    #[test]
    fn a_session_with_written_standalone_compaction_keeps_it_when_a_document_omits_it() {
        let mut logged = LoggedDrive::open(standalone_compaction_config(None, None), &[]);
        let revision = logged.drive.state().lifecycle.config_revision;
        let unchanged = logged
            .drive
            .admit_command(
                CoreAgentCommand::ReplaceSessionConfig {
                    expected_revision: None,
                    config: config(),
                },
                50,
            )
            .expect("admit");
        assert!(
            !matches!(unchanged, CoreAgentAction::AppendEvents { .. }),
            "the same document as written"
        );
        assert_eq!(logged.drive.state().lifecycle.config_revision, revision);

        let mut changed = config();
        changed.limits.max_turns = Some(5);
        logged.admit(CoreAgentCommand::ReplaceSessionConfig {
            expected_revision: None,
            config: changed,
        });
        let state = logged.drive.state();
        assert_eq!(state.lifecycle.config_revision, revision + 1);
        assert_eq!(
            state.lifecycle.config.as_ref().unwrap().context.compaction,
            Some(standalone(None, None))
        );
        assert_eq!(
            compaction_source(&logged.drive),
            crate::CompactionModeSource::Session
        );
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_model_default_compaction_applies_when_the_session_sets_none() {
        let mut logged = LoggedDrive::open(config(), &["search"]);
        let policy = standalone(Some(500), Some(200));
        logged.admit(run_with_facts(
            user_input(BlobRef::from_bytes(b"input")),
            crate::RunModelFacts {
                model_defaults: crate::ModelSettingDefaults {
                    compaction: Some(policy.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
        ));
        let request = logged.until_generate();
        assert_eq!(request.request.compaction, Some(policy.clone()));
        assert_eq!(
            compaction_source(&logged.drive),
            crate::CompactionModeSource::Model
        );
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call-1", "search")],
        ));
        let batch = logged.until_tools();
        let action = logged
            .drive
            .resume_tool_batch(completed_tool_result(&batch), 80)
            .expect("batch");
        logged.commit(action);
        counted_tool_turn(&mut logged, 600);
        let compaction = until_compaction(&mut logged);
        assert_eq!(compaction.request.target_tokens, Some(200));
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_session_compaction_wins_over_the_model_default() {
        let mut config = config();
        config.context.compaction = Some(CompactionPolicy::Disabled);
        let mut logged = LoggedDrive::open(config, &["search"]);
        logged.admit(run_with_facts(
            user_input(BlobRef::from_bytes(b"input")),
            crate::RunModelFacts {
                model_defaults: crate::ModelSettingDefaults {
                    compaction: Some(standalone(Some(500), None)),
                    ..Default::default()
                },
                ..Default::default()
            },
        ));
        let request = logged.until_generate();
        assert_eq!(request.request.compaction, Some(CompactionPolicy::Disabled));
        assert_eq!(
            compaction_source(&logged.drive),
            crate::CompactionModeSource::Session
        );
        counted_tool_turn_from(&mut logged, request, 600);
        let next = logged.until_generate();
        assert_eq!(next.request.compaction, Some(CompactionPolicy::Disabled));
        logged.assert_replays(|_| {});
    }

    /// `counted_tool_turn` for a generation already planned.
    fn counted_tool_turn_from(
        logged: &mut LoggedDrive,
        request: LlmGenerationRequest,
        tokens: u32,
    ) {
        let call = observed_call(&format!("call-{}", request.turn_id), "search");
        let mut result = tool_call_turn(&request, LlmFinish::ToolCalls, vec![call]);
        result.facts.context_token_estimate = Some(TokenEstimate {
            tokens,
            quality: crate::TokenEstimateQuality::ProviderCounted,
        });
        logged.resume(result);
        let batch = logged.until_tools();
        let action = logged
            .drive
            .resume_tool_batch(completed_tool_result(&batch), 80)
            .expect("batch");
        logged.commit(action);
    }

    #[test]
    fn idle_manual_compaction_uses_the_last_generations_facts() {
        let mut logged = LoggedDrive::open(config(), &[]);
        let facts = crate::RunModelFacts {
            input_limit_tokens: None,
            input_types: input_types(&[crate::ModelInputType::Text]),
            model_defaults: crate::ModelSettingDefaults {
                compaction: Some(standalone(None, Some(250))),
                ..Default::default()
            },
        };
        for text in [&b"first"[..], b"second"] {
            logged.admit(run_with_facts(
                user_input(BlobRef::from_bytes(text)),
                facts.clone(),
            ));
            let request = logged.until_generate();
            logged.resume(final_turn(&request));
            assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        }
        let generation = logged
            .drive
            .state()
            .context
            .last_generation
            .clone()
            .expect("a generation ran");
        assert_eq!(generation.input_types, facts.input_types);
        assert_eq!(generation.model_defaults, facts.model_defaults);
        assert_eq!(
            compaction_source(&logged.drive),
            crate::CompactionModeSource::Model
        );

        logged.admit(CoreAgentCommand::CompactContext);
        let compaction = until_compaction(&mut logged);
        assert_eq!(compaction.request.target_tokens, Some(250));
        assert_eq!(compaction.request.input_types, facts.input_types);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_request_carries_the_runs_input_types_and_model_defaults() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.admit(run_with_facts(
            user_input(BlobRef::from_bytes(b"input")),
            crate::RunModelFacts {
                input_limit_tokens: Some(64_000),
                input_types: input_types(&[
                    crate::ModelInputType::Text,
                    crate::ModelInputType::Image,
                ]),
                model_defaults: crate::ModelSettingDefaults {
                    reasoning_effort: Some("low".to_owned()),
                    max_output_tokens: Some(4_096),
                    compaction: None,
                },
            },
        ));
        let request = logged.until_generate();
        assert_eq!(
            request.request.input_types,
            input_types(&[crate::ModelInputType::Text, crate::ModelInputType::Image])
        );
        assert_eq!(request.request.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(request.request.output_limit, Some(4_096));

        // A reduction of the log plans the same request: the facts come from the log.
        let mut replayed =
            CoreAgentDrive::from_replayed(logged.drive.session_id().clone(), CoreAgentState::new());
        replayed
            .resume_appended(
                logged
                    .log
                    .iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .expect("the log replays");
        let CoreAgentAction::GenerateLlm { request: again } =
            replayed.next_action_unbounded(60).expect("next action")
        else {
            panic!("expected the planned generation again");
        };
        assert_eq!(
            again.request.request_fingerprint,
            request.request.request_fingerprint
        );
        assert_eq!(again.request, request.request);
    }

    #[test]
    fn a_run_refuses_attachments_its_model_cannot_read() {
        let mut logged = LoggedDrive::open(completions_config(), &[]);
        let images_only = crate::RunModelFacts {
            input_types: input_types(&[crate::ModelInputType::Text, crate::ModelInputType::Image]),
            ..Default::default()
        };
        let mut input = user_input(BlobRef::from_bytes(b"read this"));
        input.push(media_input("application/pdf"));
        let rejection = rejection_of(
            logged
                .drive
                .admit_command(run_with_facts(input, images_only.clone()), 20)
                .expect_err("the model reads no PDFs"),
        );
        assert_eq!(rejection.kind, CommandRejectionKind::InputTypeUnsupported);
        assert_eq!(
            rejection.message,
            "gpt-test does not accept PDFs, so the attached application/pdf cannot be sent"
        );
        assert!(logged.drive.state().runs.queued.is_empty());

        let mut input = user_input(BlobRef::from_bytes(b"look"));
        input.push(media_input("image/png"));
        logged.admit(run_with_facts(input, images_only));
        assert_eq!(logged.drive.state().runs.queued.len(), 1);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn steering_refuses_attachments_the_runs_model_cannot_read() {
        let mut logged = LoggedDrive::open(completions_config(), &[]);
        logged.admit(run_with_facts(
            user_input(BlobRef::from_bytes(b"input")),
            crate::RunModelFacts {
                input_types: input_types(&[crate::ModelInputType::Text]),
                ..Default::default()
            },
        ));
        let request = logged.until_generate();
        let rejection = rejection_of(
            logged
                .drive
                .admit_command(
                    CoreAgentCommand::RequestRunSteering {
                        run_id: request.run_id,
                        submission_id: crate::SubmissionId::new("steer-image"),
                        input: vec![media_input("image/png")],
                        requested_by: None,
                    },
                    20,
                )
                .expect_err("the model reads text only"),
        );
        assert_eq!(rejection.kind, CommandRejectionKind::InputTypeUnsupported);
        assert_eq!(
            rejection.message,
            "gpt-test accepts text only, so the attached image/png cannot be sent"
        );
        logged.steer(request.run_id, b"plain text");
        logged.assert_replays(|_| {});
    }

    #[test]
    fn unknown_input_types_refuse_no_attachment() {
        let mut logged = LoggedDrive::open(completions_config(), &[]);
        let mut input = user_input(BlobRef::from_bytes(b"read this"));
        input.push(media_input("application/pdf"));
        input.push(media_input("image/png"));
        logged.admit(run_with_facts(input, crate::RunModelFacts::default()));
        assert_eq!(logged.drive.state().runs.queued.len(), 1);
    }

    #[test]
    fn invalid_model_facts_refuse_the_run() {
        let mut logged = LoggedDrive::open(completions_config(), &[]);
        for facts in [
            crate::RunModelFacts {
                input_limit_tokens: Some(0),
                ..Default::default()
            },
            crate::RunModelFacts {
                input_types: input_types(&[]),
                ..Default::default()
            },
            crate::RunModelFacts {
                model_defaults: crate::ModelSettingDefaults {
                    compaction: Some(CompactionPolicy::ProviderTriggered {
                        compact_threshold_tokens: None,
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
        ] {
            let rejection = rejection_of(
                logged
                    .drive
                    .admit_command(
                        run_with_facts(user_input(BlobRef::from_bytes(b"input")), facts),
                        20,
                    )
                    .expect_err("facts planning cannot use"),
            );
            assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
        }
    }

    /// A run an answer starts is admitted in the harness, without run preparation. It
    /// takes the facts the last generation recorded for the same model, and its limit
    /// only when the session declares none.
    #[test]
    fn an_interaction_started_run_takes_the_last_generations_facts() {
        let facts = crate::RunModelFacts {
            input_limit_tokens: Some(90_000),
            input_types: input_types(&[crate::ModelInputType::Text, crate::ModelInputType::Image]),
            model_defaults: crate::ModelSettingDefaults {
                reasoning_effort: Some("low".to_owned()),
                ..Default::default()
            },
        };
        let mut declared = config();
        declared.context.input_limit_tokens = Some(50_000);
        let without_limit = crate::RunModelFacts {
            input_limit_tokens: None,
            ..facts.clone()
        };
        for (config, recorded, inherited) in [
            (config(), facts.clone(), facts.clone()),
            (declared, without_limit.clone(), without_limit),
        ] {
            let mut logged = LoggedDrive::open(config, &["fn_a"]);
            logged.admit(run_with_facts(
                user_input(BlobRef::from_bytes(b"input")),
                recorded,
            ));
            let request = logged.until_generate();
            logged.resume(tool_call_turn(
                &request,
                LlmFinish::ToolCalls,
                vec![observed_call("call_q", "fn_a")],
            ));
            let batch = logged.until_tools();
            logged_call_result(
                &mut logged,
                batch.batch_id,
                per_call_result(
                    &batch.calls[0].call_id,
                    ToolCallStatus::Succeeded,
                    vec![question_effect()],
                ),
            );
            let request = logged.until_generate();
            logged.resume(final_turn(&request));
            assert!(matches!(logged.pump(), CoreAgentAction::Idle));

            let entries = logged.admit(answer(crate::InteractionAction::Accept, "answer-1"));
            let accepted = entries
                .iter()
                .find_map(|entry| match &entry.event {
                    CoreAgentEvent::Run(RunEvent::Accepted(run)) => Some(run),
                    _ => None,
                })
                .expect("the answer starts a run");
            assert_eq!(accepted.model_facts, inherited);
            logged.assert_replays(|_| {});
        }
    }

    /// Discovery failed: the run has no limit, and the provider's overflow does the work.
    #[test]
    fn a_run_without_a_resolved_capacity_falls_back_to_the_context_limit_error() {
        let mut logged = LoggedDrive::open(standalone_compaction_config(None, None), &["search"]);
        logged.admit(run_with_capacity(None, None));
        counted_tool_turn(&mut logged, 100_000);
        let request = logged.until_generate();
        assert_eq!(compaction_requests(&logged), 0);
        logged.resume(generation_result(
            &request,
            LlmGenerationStatus::Succeeded,
            LlmFinish::ContextLimit,
            Vec::new(),
            Vec::new(),
        ));
        until_compaction(&mut logged);
        assert!(logged.log.iter().any(|entry| matches!(
            &entry.event,
            CoreAgentEvent::Context(ContextEvent::CompactionRequested { trigger, .. })
                if *trigger == ContextCompactionTrigger::ContextLimit
        )));
    }

    #[test]
    fn a_zero_capacity_is_refused_at_admission() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("zero"), CoreAgentState::new());
        open_session(&mut drive);
        let rejection = rejection_of(
            drive
                .admit_command(run_with_capacity(None, Some(0)), 20)
                .expect_err("a limit of nothing"),
        );
        assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
    }

    /// A retried submission finds whatever discovery says by then. That is not a change
    /// the client made, so it is the same submission whichever state the run is in.
    #[test]
    fn a_retry_with_another_capacity_is_the_same_submission() {
        let flips = [
            (None, Some(200_000)),
            (Some(200_000), None),
            (Some(200_000), Some(1_000_000)),
        ];
        let assert_same = |logged: &mut LoggedDrive, retried: Option<u32>| {
            let before = logged.drive.state().clone();
            let action = logged
                .drive
                .admit_command(run_with_capacity(Some("retried"), retried), 500)
                .expect("the same submission");
            assert!(!matches!(action, CoreAgentAction::AppendEvents { .. }));
            assert_eq!(logged.drive.state(), &before);
        };
        for (first, retried) in flips {
            // Queued, behind a run that is in flight.
            let mut logged = LoggedDrive::open(config(), &[]);
            logged.request_run(b"ahead");
            let ahead = logged.until_generate();
            logged.admit(run_with_capacity(Some("retried"), first));
            assert_eq!(logged.drive.state().runs.queued.len(), 1);
            assert_same(&mut logged, retried);

            // Active.
            logged.resume(final_turn(&ahead));
            let request = logged.until_generate();
            assert_eq!(
                logged
                    .drive
                    .state()
                    .runs
                    .active
                    .as_ref()
                    .unwrap()
                    .model_facts
                    .input_limit_tokens,
                first
            );
            assert_same(&mut logged, retried);

            // Finished, which keeps only the digest.
            logged.resume(final_turn(&request));
            assert!(matches!(logged.pump(), CoreAgentAction::Idle));
            assert_same(&mut logged, retried);
            logged.assert_replays(|_| {});
        }
    }

    #[test]
    fn generation_metadata_and_usage_observation_survive_replay_with_distinct_lifetimes() {
        let session_id = SessionId::new("generation-observation");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let mut config = config();
        config.context.compaction = Some(CompactionPolicy::Disabled);
        open_session_with_config(&mut drive, config);
        let mut overrides = run_config();
        overrides.model_override = Some(ModelSelection {
            model: "override-model".into(),
            ..drive
                .state()
                .lifecycle
                .config
                .as_ref()
                .unwrap()
                .model
                .clone()
        });
        let action = drive
            .admit_command(
                CoreAgentCommand::RequestRun(RunRequestCommand {
                    requested_by: None,
                    notify_on_terminal: Vec::new(),
                    submission_id: None,
                    source: RunRequestSource::Input {
                        input: user_input(BlobRef::from_bytes(b"input")),
                    },
                    run_config: overrides,
                    model_facts: crate::RunModelFacts {
                        input_limit_tokens: Some(64_000),
                        ..Default::default()
                    },
                }),
                20,
            )
            .unwrap();
        commit_action(&mut drive, action);
        let request = drive_until_generate(&mut drive);
        let checkpoint = drive.state().clone();
        let action = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: request.run_id,
                    turn_id: request.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: None,
                    rejected_entry_ids: Vec::new(),
                    context_entries: vec![message_input(
                        ContextMessageRole::Assistant,
                        BlobRef::from_bytes(b"answer"),
                    )],
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: None,
                        finish: LlmFinish::Stop,
                        usage: Some(crate::LlmUsage {
                            input_tokens: Some(100),
                            output_tokens: Some(20),
                            reasoning_tokens: None,
                            total_tokens: Some(120),
                            cached_input_tokens: None,
                            cache_write_input_tokens: None,
                            cache_miss_input_tokens: None,
                        }),
                        tool_calls: vec![],
                        approval_requests: vec![],
                        context_token_estimate: Some(TokenEstimate {
                            tokens: 100,
                            quality: crate::TokenEstimateQuality::ProviderCounted,
                        }),
                    },
                },
                80,
            )
            .unwrap();
        let mut events = commit_action(&mut drive, action);
        assert_eq!(drive.state().context.observed_tokens(), Some(120));
        assert_eq!(
            drive.state().context.last_generation_model(),
            Some(&request.request.model)
        );
        for now in 81..100 {
            let action = drive.next_action(now, 64).unwrap();
            if matches!(action, CoreAgentAction::Idle) {
                break;
            }
            events.extend(commit_action(&mut drive, action));
        }
        assert!(drive.state().runs.active.is_none());
        assert_eq!(
            crate::compaction_input_limit_tokens(drive.state()),
            Some(64_000)
        );
        assert_eq!(drive.state().context.observed_tokens(), Some(120));
        let action = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("client.additional"),
                    entry: message_input(
                        ContextMessageRole::User,
                        BlobRef::from_bytes(b"new context"),
                    ),
                },
                101,
            )
            .unwrap();
        events.extend(commit_action(&mut drive, action));
        assert_eq!(drive.state().context.observed_tokens(), None);
        assert_eq!(
            crate::compaction_input_limit_tokens(drive.state()),
            Some(64_000)
        );
        assert_eq!(
            drive.state().context.last_generation_model(),
            Some(&request.request.model)
        );
        let mut replay = CoreAgentDrive::from_replayed(session_id, checkpoint);
        replay
            .resume_appended(
                events
                    .iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .unwrap();
        assert_eq!(replay.state(), drive.state());
    }

    #[test]
    fn disabled_blocks_overflow_recovery_but_explicit_compaction_still_works() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("disabled"), CoreAgentState::new());
        let mut config = config();
        config.context.compaction = Some(CompactionPolicy::Disabled);
        open_session_with_config(&mut drive, config);
        upsert(
            &mut drive,
            "client.old",
            message_input(
                ContextMessageRole::User,
                BlobRef::from_bytes(b"old history"),
            ),
            12,
        );
        let action = drive
            .admit_command(CoreAgentCommand::CompactContext, 13)
            .unwrap();
        commit_action(&mut drive, action);
        let CoreAgentAction::CompactContext { request } = drive.next_action(14, 64).unwrap() else {
            panic!("explicit compact must work");
        };
        let action = drive
            .resume_context_compaction(
                ContextCompactionResult {
                    session_id: request.session_id,
                    context_revision: request.request.context.context_revision,
                    status: ContextCompactionStatus::Succeeded,
                    failure_ref: None,
                    context_entries: vec![message_input(
                        ContextMessageRole::User,
                        BlobRef::from_bytes(b"summary"),
                    )],
                    usage: None,
                    calls: 1,
                },
                15,
            )
            .unwrap();
        commit_action(&mut drive, action);
        assert_eq!(
            drive
                .state()
                .lifecycle
                .config
                .as_ref()
                .unwrap()
                .context
                .compaction,
            Some(CompactionPolicy::Disabled)
        );
        request_run(&mut drive, BlobRef::from_bytes(b"current work"));
        let request = drive_until_generate(&mut drive);
        let action = drive
            .resume_generation(overflow_result(&request), 80)
            .unwrap();
        commit_action(&mut drive, action);
        for now in 81..100 {
            let action = drive.next_action(now, 64).unwrap();
            assert!(!matches!(action, CoreAgentAction::CompactContext { .. }));
            if matches!(action, CoreAgentAction::Idle) {
                break;
            }
            commit_action(&mut drive, action);
        }
        let record = drive.state().runs.finished.last().unwrap();
        assert_eq!(record.status, RunStatus::Failed);
        assert_eq!(
            record.failure.as_ref().unwrap().kind,
            RunFailureKind::ContextFailure
        );
        assert_eq!(
            record.failure.as_ref().unwrap().message_ref,
            Some(BlobRef::from_bytes(b"provider context length exceeded"))
        );
    }

    #[test]
    fn unknown_limits_recover_twice_in_the_same_run_and_replay_atomically() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("overflow"), CoreAgentState::new());
        open_session(&mut drive);
        upsert(
            &mut drive,
            "client.history",
            message_input(
                ContextMessageRole::User,
                BlobRef::from_bytes(b"older history"),
            ),
            12,
        );
        request_run(&mut drive, BlobRef::from_bytes(b"current work"));
        let mut request = drive_until_generate(&mut drive);
        let run_id = request.run_id;
        for attempt in 1..=2 {
            let checkpoint = drive.state().clone();
            let mut overflow = overflow_result(&request);
            let partial_ref = BlobRef::from_bytes(b"discarded partial tool call");
            let mut partial = message_input(ContextMessageRole::Assistant, partial_ref.clone());
            partial.kind = ContextEntryKind::ToolCall {
                call_id: crate::ToolCallId::new("unanswered"),
                name: ToolName::new("tool"),
            };
            overflow.context_entries.push(partial);
            let action = drive.resume_generation(overflow, 80).unwrap();
            let mut events = commit_action(&mut drive, action);
            assert!(
                !drive
                    .state()
                    .context
                    .entries
                    .iter()
                    .any(|entry| entry.content.content_ref == partial_ref)
            );
            let compact = loop {
                let action = drive.next_action(81, 64).unwrap();
                if let CoreAgentAction::CompactContext { request } = action {
                    break request;
                }
                events.extend(commit_action(&mut drive, action));
            };
            assert_eq!(
                drive
                    .state()
                    .runs
                    .active
                    .as_ref()
                    .unwrap()
                    .context_recovery
                    .attempts,
                attempt
            );
            assert_eq!(drive.state().runs.active.as_ref().unwrap().run_id, run_id);
            let covered = &compact.request.covered_entry_ids;
            let tail: Vec<_> = drive
                .state()
                .context
                .entries
                .iter()
                .filter(|entry| !covered.contains(&entry.entry_id))
                .cloned()
                .collect();
            let action = drive
                .resume_context_compaction(
                    ContextCompactionResult {
                        session_id: compact.session_id,
                        context_revision: compact.request.context.context_revision,
                        status: ContextCompactionStatus::Succeeded,
                        failure_ref: None,
                        context_entries: vec![message_input(
                            ContextMessageRole::User,
                            BlobRef::from_bytes(format!("summary {attempt}").as_bytes()),
                        )],
                        usage: None,
                        calls: 1,
                    },
                    82,
                )
                .unwrap();
            events.extend(commit_action(&mut drive, action));
            for entry in tail {
                assert!(drive.state().context.entries.contains(&entry));
            }
            assert!(
                !drive
                    .state()
                    .context
                    .entries
                    .iter()
                    .any(|entry| covered.contains(&entry.entry_id))
            );
            request = loop {
                let action = drive.next_action(83, 64).unwrap();
                if let CoreAgentAction::GenerateLlm { request } = action {
                    break request;
                }
                events.extend(commit_action(&mut drive, action));
            };
            assert_eq!(request.run_id, run_id);
            let mut replay = CoreAgentDrive::from_replayed(SessionId::new("overflow"), checkpoint);
            replay
                .resume_appended(
                    events
                        .iter()
                        .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                        .collect(),
                )
                .unwrap();
            assert_eq!(replay.state(), drive.state());
        }
        let action = drive
            .resume_generation(overflow_result(&request), 90)
            .unwrap();
        commit_action(&mut drive, action);
        for now in 91..110 {
            let action = drive.next_action(now, 64).unwrap();
            assert!(!matches!(action, CoreAgentAction::CompactContext { .. }));
            if matches!(action, CoreAgentAction::Idle) {
                break;
            }
            commit_action(&mut drive, action);
        }
        assert_eq!(
            drive.state().runs.finished.last().unwrap().status,
            RunStatus::Failed
        );
        assert!(drive.state().runs.active.is_none());
        request_run(&mut drive, BlobRef::from_bytes(b"new work"));
        let next = drive_until_generate(&mut drive);
        assert_ne!(next.run_id, run_id);
        assert_eq!(
            drive.state().runs.active.as_ref().unwrap().context_recovery,
            crate::ContextRecoveryState::default()
        );
    }

    #[test]
    fn manual_compaction_queues_without_invalidating_an_inflight_request() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("queued"), CoreAgentState::new());
        open_session(&mut drive);
        upsert(
            &mut drive,
            "client.history",
            message_input(
                ContextMessageRole::User,
                BlobRef::from_bytes(b"older history"),
            ),
            12,
        );
        request_run(&mut drive, BlobRef::from_bytes(b"current work"));
        let request = drive_until_generate(&mut drive);
        let revision = drive.state().context.revision;
        let action = drive
            .admit_command(CoreAgentCommand::CompactContext, 80)
            .unwrap();
        commit_action(&mut drive, action);
        assert!(drive.state().context.compaction.is_queued());
        assert_eq!(drive.state().context.revision, revision);
        let restored: CoreAgentState =
            serde_json::from_slice(&serde_json::to_vec(drive.state()).unwrap()).unwrap();
        assert_eq!(&restored, drive.state());
        assert!(restored.context.compaction.is_queued());
        assert_eq!(
            next_generation_request(&SessionId::new("queued"), drive.state())
                .unwrap()
                .unwrap(),
            request
        );
        let action = drive
            .resume_generation(overflow_result(&request), 81)
            .unwrap();
        commit_action(&mut drive, action);
        let compact = loop {
            let action = drive.next_action(82, 64).unwrap();
            if let CoreAgentAction::CompactContext { request } = action {
                break request;
            }
            commit_action(&mut drive, action);
        };
        assert_eq!(
            drive
                .state()
                .context
                .compaction
                .pending_plan()
                .unwrap()
                .trigger,
            ContextCompactionTrigger::Manual
        );
        assert!(!compact.request.covered_entry_ids.is_empty());
        let restored: CoreAgentState =
            serde_json::from_slice(&serde_json::to_vec(drive.state()).unwrap()).unwrap();
        assert_eq!(
            next_context_compaction_request(&SessionId::new("queued"), &restored)
                .unwrap()
                .unwrap(),
            compact
        );
        let preserved = drive.state().context.entries.clone();
        let action = drive
            .admit_command(
                CoreAgentCommand::CancelRun {
                    run_id: request.run_id,
                    requested_by: None,
                },
                83,
            )
            .unwrap();
        commit_action(&mut drive, action);
        for now in 84..100 {
            let action = drive.next_action(now, 64).unwrap();
            assert!(!matches!(action, CoreAgentAction::CompactContext { .. }));
            if matches!(action, CoreAgentAction::Idle) {
                break;
            }
            commit_action(&mut drive, action);
        }
        assert!(!drive.state().context.compaction.is_pending());
        assert_eq!(drive.state().context.entries, preserved);
        assert_eq!(
            drive.state().runs.finished.last().unwrap().status,
            RunStatus::Cancelled
        );
    }

    #[test]
    fn failed_manual_standalone_compaction_clears_pending_state() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        open_session_with_config(&mut drive, standalone_compaction_config(None, Some(256)));
        let upsert = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("client.native"),
                    entry: provider_opaque_input(BlobRef::from_bytes(b"native context")),
                },
                20,
            )
            .expect("context edit");
        commit_action(&mut drive, upsert);

        let request_compaction = drive
            .admit_command(CoreAgentCommand::CompactContext, 30)
            .expect("manual compaction");
        commit_action(&mut drive, request_compaction);

        let CoreAgentAction::CompactContext { request } =
            drive.next_action(31, 64).expect("compact action")
        else {
            panic!("expected compact action");
        };
        let compaction_task = &request.request;
        let failure_ref = BlobRef::from_bytes(b"compact failed");
        let completed = drive
            .resume_context_compaction(
                ContextCompactionResult {
                    usage: None,
                    calls: 0,
                    session_id,
                    context_revision: compaction_task.context.context_revision,
                    status: ContextCompactionStatus::Failed,
                    failure_ref: Some(failure_ref.clone()),
                    context_entries: Vec::new(),
                },
                32,
            )
            .expect("resume failed compaction");
        let completed_entries = commit_action(&mut drive, completed);

        let CoreAgentEvent::Context(ContextEvent::CompactionFinished {
            status,
            failure_ref: event_failure_ref,
            ..
        }) = &completed_entries[0].event
        else {
            panic!("expected compaction finished");
        };
        assert_eq!(status, &ContextCompactionStatus::Failed);
        assert_eq!(event_failure_ref.as_ref(), Some(&failure_ref));
        assert!(!drive.state().context.compaction.is_pending());
        assert!(matches!(
            drive.next_action(33, 64).expect("next action"),
            CoreAgentAction::Idle
        ));
    }

    #[test]
    fn pending_standalone_compaction_blocks_context_mutations_and_runs() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        open_session_with_config(&mut drive, standalone_compaction_config(None, Some(256)));
        let upsert = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("client.native"),
                    entry: provider_opaque_input(BlobRef::from_bytes(b"native context")),
                },
                20,
            )
            .expect("context edit");
        commit_action(&mut drive, upsert);

        let request_compaction = drive
            .admit_command(CoreAgentCommand::CompactContext, 30)
            .expect("manual compaction");
        commit_action(&mut drive, request_compaction);

        let run_error = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"new work")),
                    run_config(),
                ),
                31,
            )
            .expect_err("run should be rejected while compaction is pending");
        assert!(matches!(
            run_error,
            CoreAgentDriveError::Command(CommandError::Rejected(ref rejection))
                if rejection.kind == CommandRejectionKind::ActiveWork
        ));

        let edit_error = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("client.native.2"),
                    entry: provider_opaque_input(BlobRef::from_bytes(b"changed context")),
                },
                32,
            )
            .expect_err("context edit should be rejected while compaction is pending");
        assert!(matches!(
            edit_error,
            CoreAgentDriveError::Command(CommandError::Rejected(ref rejection))
                if rejection.kind == CommandRejectionKind::ActiveWork
        ));
    }

    #[test]
    fn high_watermark_standalone_compaction_waits_for_a_run() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        open_session_with_config(&mut drive, standalone_compaction_config(Some(10), Some(4)));

        for (index, tokens) in [6, 5].into_iter().enumerate() {
            let upsert = drive
                .admit_command(
                    CoreAgentCommand::UpsertContext {
                        expected_revision: None,
                        key: ContextEntryKey::new(format!("client.native.{index}")),
                        entry: provider_opaque_input_with_tokens(
                            BlobRef::from_bytes(format!("native {index}").as_bytes()),
                            tokens,
                        ),
                    },
                    20 + index as u64,
                )
                .expect("context edit");
            commit_action(&mut drive, upsert);
        }
        let entry_ids = drive
            .state()
            .context
            .entries
            .iter()
            .map(|entry| entry.entry_id)
            .collect::<Vec<_>>();

        assert!(matches!(
            drive.next_action(30, 64).expect("nothing to do yet"),
            CoreAgentAction::Idle
        ));
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let start = drive.next_action(30, 64).expect("start the run");
        commit_action(&mut drive, start);

        let action = drive.next_action(30, 64).expect("high watermark plan");
        let requested_entries = commit_action(&mut drive, action);
        let CoreAgentEvent::Context(ContextEvent::CompactionRequested { trigger, .. }) =
            &requested_entries[0].event
        else {
            panic!("expected compaction request");
        };
        assert_eq!(trigger, &ContextCompactionTrigger::HighWatermark);

        let CoreAgentAction::CompactContext { request } =
            drive.next_action(31, 64).expect("compact action")
        else {
            panic!("expected compact action");
        };
        assert_eq!(request.session_id, session_id);
        let compaction_task = &request.request;
        assert_eq!(compaction_task.target_tokens, Some(4));
        assert_eq!(compaction_task.context.entry_ids(), entry_ids);
        assert_eq!(
            compaction_task
                .context
                .token_estimate
                .as_ref()
                .map(|estimate| estimate.tokens),
            Some(11)
        );
    }

    #[test]
    fn high_watermark_standalone_compaction_uses_compactable_context_estimate() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        open_session_with_config(&mut drive, standalone_compaction_config(Some(10), Some(4)));

        let instructions = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("instructions.100.base"),
                    entry: instruction_input(BlobRef::from_bytes(b"base instructions")),
                },
                20,
            )
            .expect("instruction edit");
        commit_action(&mut drive, instructions);
        let context = drive
            .admit_command(
                CoreAgentCommand::UpsertContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("client.native"),
                    entry: provider_opaque_input_with_tokens(
                        BlobRef::from_bytes(b"native context"),
                        11,
                    ),
                },
                21,
            )
            .expect("context edit");
        commit_action(&mut drive, context);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let start = drive.next_action(30, 64).expect("start the run");
        commit_action(&mut drive, start);

        let action = drive.next_action(30, 64).expect("high watermark plan");
        let requested_entries = commit_action(&mut drive, action);
        assert!(matches!(
            requested_entries[0].event,
            CoreAgentEvent::Context(ContextEvent::CompactionRequested {
                trigger: ContextCompactionTrigger::HighWatermark,
                ..
            })
        ));

        let CoreAgentAction::CompactContext { request } =
            drive.next_action(31, 64).expect("compact action")
        else {
            panic!("expected compact action");
        };
        assert_eq!(request.session_id, session_id);
        let compaction_task = &request.request;
        assert_eq!(
            compaction_task.covered_entry_ids.len(),
            1,
            "instructions accompany compaction without being replaced"
        );
        assert!(matches!(
            compaction_task.context.entries[1].kind,
            ContextEntryKind::ProviderOpaque
        ));
        assert_eq!(
            compaction_task
                .context
                .token_estimate
                .as_ref()
                .map(|estimate| estimate.tokens),
            None
        );
    }

    #[test]
    fn stale_context_base_revision_is_rejected() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let start_run = drive.next_action(21, 64).expect("start run");
        commit_action(&mut drive, start_run);
        let materialize_input = drive.next_action(22, 64).expect("materialize input");
        commit_action(&mut drive, materialize_input);

        let entry_id = drive.state().context.entries[0].entry_id;
        assert_eq!(drive.state().context.revision, 1);
        let error = commit_core_event_result(
            &mut drive,
            CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                base_revision: 0,
                entry_ids: vec![entry_id],
                reason: ContextRemovalReason::ProviderCompacted,
            }),
            30,
        )
        .expect_err("stale base revision must fail");

        assert!(matches!(error, CoreAgentDriveError::Domain(_)));
        assert_eq!(drive.state().context.entries.len(), 1);
    }

    #[test]
    fn duplicate_key_entries_in_one_context_event_are_rejected() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        let key = ContextEntryKey::new("client.note");
        let base_revision = drive.state().context.revision;

        let error = commit_core_event_result(
            &mut drive,
            CoreAgentEvent::Context(ContextEvent::entries_applied(
                base_revision,
                vec![
                    context_edit_entry(1, Some(key.clone()), b"first"),
                    context_edit_entry(2, Some(key), b"second"),
                ],
            )),
            20,
        )
        .expect_err("duplicate keys must fail");

        assert!(matches!(error, CoreAgentDriveError::Domain(_)));
        assert!(drive.state().context.entries.is_empty());
        assert_eq!(drive.state().id_cursors.last_context_entry_id, 0);
    }

    #[test]
    fn missing_context_key_removal_is_rejected_at_admission() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);

        let error = drive
            .admit_command(
                CoreAgentCommand::RemoveContext {
                    expected_revision: None,
                    key: ContextEntryKey::new("client.note"),
                },
                20,
            )
            .expect_err("missing key removal must fail");

        let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error else {
            panic!("expected rejected command");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::UnknownReference);
    }

    #[test]
    fn steering_rejects_a_previous_run_target_and_replays_the_matching_target() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("steering-target"), CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"first"));
        let first = drive_until_generate(&mut drive).run_id;
        let cancel = drive
            .admit_command(CoreAgentCommand::ForceCancelRun { run_id: first }, 40)
            .unwrap();
        commit_action(&mut drive, cancel);
        request_run(&mut drive, BlobRef::from_bytes(b"second"));
        let second = drive_until_generate(&mut drive).run_id;
        assert_ne!(first, second);
        let checkpoint = drive.state().clone();
        let error = drive
            .admit_command(
                CoreAgentCommand::RequestRunSteering {
                    submission_id: crate::SubmissionId::new("steer-2"),
                    requested_by: None,
                    run_id: first,
                    input: user_input(BlobRef::from_bytes(b"stale")),
                },
                50,
            )
            .unwrap_err();
        assert!(
            matches!(error, CoreAgentDriveError::Command(CommandError::Rejected(rejection))
            if rejection.kind == crate::CommandRejectionKind::UnknownReference)
        );
        assert_eq!(drive.state(), &checkpoint);
        let valid = drive
            .admit_command(
                CoreAgentCommand::RequestRunSteering {
                    submission_id: crate::SubmissionId::new("steer-3"),
                    requested_by: None,
                    run_id: second,
                    input: user_input(BlobRef::from_bytes(b"current")),
                },
                51,
            )
            .unwrap();
        let entries = commit_action(&mut drive, valid);
        assert_eq!(
            entries[0].joins.submission_id.as_ref(),
            Some(&crate::SubmissionId::new("steer-3"))
        );
        let mut replayed = checkpoint;
        for entry in entries {
            let stored = CoreAgentCodec.encode_entry(&entry).unwrap();
            crate::apply_event(
                &mut replayed,
                &CoreAgentCodec.decode_entry(&stored).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(&replayed, drive.state());
        assert_eq!(
            drive.state().runs.active.as_ref().unwrap().steering.len(),
            1
        );
    }

    /// Steering admitted while a turn is generating stays unmaterialized until
    /// that turn and its batch complete (its request is frozen at the planned
    /// context revision and the runtime re-derives it from state); it then
    /// lands behind the tool results and before the next turn, in admission
    /// order.
    #[test]
    fn steering_materializes_after_in_flight_turn_completes() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        install_test_tool(&mut drive, "await");
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let request = drive_until_generate(&mut drive);
        assert_eq!(openai_items(&request).len(), 1);

        let steering_one = drive
            .admit_command(
                CoreAgentCommand::RequestRunSteering {
                    submission_id: crate::SubmissionId::new("steer-4"),
                    requested_by: None,
                    run_id: crate::RunId::new(1),
                    input: user_input(BlobRef::from_bytes(b"steering one")),
                },
                30,
            )
            .expect("steering one");
        commit_action(&mut drive, steering_one);
        let steering_two = drive
            .admit_command(
                CoreAgentCommand::RequestRunSteering {
                    submission_id: crate::SubmissionId::new("steer-5"),
                    requested_by: None,
                    run_id: crate::RunId::new(1),
                    input: user_input(BlobRef::from_bytes(b"steering two")),
                },
                31,
            )
            .expect("steering two");
        commit_action(&mut drive, steering_two);

        // In flight: the drive re-issues the same generation request (the
        // hosted runtime re-derives it from state) and nothing materializes.
        let reissued = drive.next_action(32, 64).expect("next action");
        let CoreAgentAction::GenerateLlm { request: again } = reissued else {
            panic!("expected the pending generation, got {reissued:?}");
        };
        assert_eq!(
            again.request.request_fingerprint,
            request.request.request_fingerprint
        );
        let active_run = drive.state().runs.active.as_ref().expect("active run");
        assert_eq!(active_run.steering.len(), 2);
        assert!(
            active_run
                .steering
                .iter()
                .all(|steering| steering.entry_ids.is_empty())
        );

        // The turn completes with a tool call; steering materializes after
        // the tool results, before the next turn.
        let resumed = drive
            .resume_generation(
                tool_call_turn(
                    &request,
                    LlmFinish::ToolCalls,
                    vec![observed_call("call_wait", "await")],
                ),
                80,
            )
            .expect("tool turn");
        commit_action(&mut drive, resumed);
        let batch = next_tool_batch_dispatch(&mut drive, 81);
        let resumed = drive
            .resume_tool_batch(completed_tool_result(&batch), 90)
            .expect("tool result");
        commit_action(&mut drive, resumed);
        let next_request = drive_until_generate(&mut drive);
        for entries in [
            next_request.request.context.entries.as_slice(),
            drive.state().context.entries.as_slice(),
        ] {
            assert_eq!(
                entry_labels(entries),
                [
                    "input",
                    "call:call_wait",
                    "result:call_wait",
                    "steer",
                    "steer"
                ]
            );
        }
        let steering_sources = next_request
            .request
            .context
            .entries
            .iter()
            .filter_map(|entry| match entry.source {
                ContextEntrySource::Steering { steering_id, .. } => Some(steering_id.as_u64()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(steering_sources, vec![1, 2]);
        let active_run = drive.state().runs.active.as_ref().expect("active run");
        assert_eq!(active_run.steering[0].entry_ids.len(), 1);
        assert_eq!(active_run.steering[1].entry_ids.len(), 1);
        assert_eq!(
            active_run.steering[0].consumed_by_turn_id,
            Some(next_request.turn_id)
        );
        assert_eq!(
            active_run.steering[1].consumed_by_turn_id,
            Some(next_request.turn_id)
        );
    }

    /// The drive's `resume_*` methods feed back what the drive yielded and refuse a
    /// parked batch, while only the unpark command takes one out of that state.
    #[test]
    fn a_parked_batch_takes_results_only_through_the_unpark_command() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let parked = park_on_wait_promise(&mut drive, &request);
        let parked = drive
            .resume_tool_batch_outcome(parked, 90)
            .expect("park tool batch");
        commit_action(&mut drive, parked);

        let refused = drive
            .resume_tool_batch_outcome(
                ToolBatchOutcome::completed(promise_tool_result(&request, "promise_2")),
                91,
            )
            .expect_err("a parked batch refuses a direct result");
        assert!(
            refused
                .to_string()
                .contains("parked tool batch must be unparked by command"),
            "{refused}"
        );

        let unparked = drive
            .admit_command(unpark_tool_batch_command(&request), 92)
            .expect("unpark command");
        let entries = commit_action(&mut drive, unparked);
        assert!(entries.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Tool(ToolEvent::BatchUnparked { .. })
        )));
    }

    /// A cancelling run still fills the active slot, so the refusal has to say what is
    /// actually wrong with it rather than read as if no run were active.
    #[test]
    fn steering_a_cancelling_run_is_refused_for_that_reason() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let cancel = drive
            .admit_command(
                CoreAgentCommand::CancelRun {
                    requested_by: None,
                    run_id: request.run_id,
                },
                90,
            )
            .expect("request cancellation");
        commit_action(&mut drive, cancel);

        let refused = drive.admit_command(
            CoreAgentCommand::RequestRunSteering {
                submission_id: crate::SubmissionId::new("steer-cancelling"),
                requested_by: None,
                run_id: request.run_id,
                input: user_input(BlobRef::from_bytes(b"too late")),
            },
            91,
        );
        let Err(CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection))) = refused
        else {
            panic!("expected a rejection, got {refused:?}");
        };
        assert_eq!(rejection.kind, crate::CommandRejectionKind::ActiveWork);
        assert!(rejection.message.contains("cancelling"), "{rejection:?}");
    }

    fn dispatch_await(
        logged: &mut LoggedDrive,
        request: &LlmGenerationRequest,
        call: &str,
    ) -> ToolInvocationBatchRequest {
        logged.resume(tool_call_turn(
            request,
            LlmFinish::ToolCalls,
            vec![observed_call(call, "await")],
        ));
        logged.until_tools()
    }

    fn park_indefinitely(logged: &mut LoggedDrive, batch: &ToolInvocationBatchRequest) {
        let outcome = parked_await_outcome_with_spec(
            batch,
            AwaitSpec {
                deadline_at_ms: None,
                ..wait_await_spec()
            },
        );
        let park = logged.drive.resume_tool_batch_outcome(outcome, 80).unwrap();
        logged.commit(park);
    }

    fn logged_await_dispatch() -> (LoggedDrive, ToolInvocationBatchRequest) {
        let mut logged = LoggedDrive::open(config(), &["timer", "await"]);
        logged.request_run(b"input");
        let first = logged.until_generate();
        logged.resume(tool_call_turn(
            &first,
            LlmFinish::ToolCalls,
            vec![observed_call("call_timer", "timer")],
        ));
        let timer = logged.until_tools();
        let outcome = ToolBatchOutcome::completed(promise_tool_result(&timer, WAIT_PROMISE_ID));
        let created = logged.drive.resume_tool_batch_outcome(outcome, 75).unwrap();
        logged.commit(created);
        let request = logged.until_generate();
        let batch = dispatch_await(&mut logged, &request, "call_wait");
        (logged, batch)
    }

    #[test]
    fn steering_interrupts_explicit_await_once_before_or_during_parking_and_replays() {
        for before_park in [true, false] {
            let (mut logged, batch) = logged_await_dispatch();
            let promises = logged.drive.state().promises.clone();
            if before_park {
                logged.steer(batch.run_id, b"steer");
            }
            park_indefinitely(&mut logged, &batch);
            if !before_park {
                logged.request_run(b"queued");
                append_note(&mut logged, "runtime.agent_message.note");
                assert_eq!(await_wake(logged.drive.state(), u64::MAX), None);
                logged.steer(batch.run_id, b"steer");
            }
            assert!(matches!(logged.pump(), CoreAgentAction::Idle));
            assert_eq!(
                await_wake(logged.drive.state(), 91),
                Some(AwaitOutcome::Interrupted)
            );
            logged.assert_replays(|_| {});
            let unpark = unpark_tool_batch_command_with_claim(&batch, AwaitOutcome::Interrupted);
            let resumed = logged.drive.admit_command(unpark.clone(), 91).unwrap();
            logged.commit(resumed);
            assert!(matches!(
                logged.drive.admit_command(unpark, 92).unwrap(),
                CoreAgentAction::Idle
            ));
            assert_eq!(logged.drive.state().promises, promises);

            let next = logged.until_generate();
            assert_eq!(next.run_id, batch.run_id);
            let labels = entry_labels(&next.request.context.entries);
            assert_eq!(
                labels
                    .iter()
                    .filter(|label| *label == "result:call_wait")
                    .count(),
                1
            );
            assert_eq!(labels.last().unwrap(), "steer");
            assert_eq!(steering_entries_in(&next.request.context.entries), 1);
            // A result can arrive on either side of the next await.
            let payload = BlobRef::from_bytes(b"late result");
            let id = PromiseId::new(WAIT_PROMISE_ID);
            let resolve = CoreAgentCommand::ResolvePromise {
                promise_id: id.clone(),
                resolution: crate::PromiseResolution::Resolved {
                    payload_ref: Some(payload.clone()),
                },
            };
            if before_park {
                logged.admit(resolve.clone());
            }
            let second = dispatch_await(&mut logged, &next, "call_again");
            park_indefinitely(&mut logged, &second);
            if !before_park {
                assert_eq!(await_wake(logged.drive.state(), u64::MAX), None);
                logged.admit(resolve);
            }
            assert_eq!(
                await_wake(logged.drive.state(), 93),
                Some(AwaitOutcome::Terminal)
            );
            assert_eq!(
                logged.drive.state().promises.promises[&id]
                    .payload_ref
                    .as_ref(),
                Some(&payload)
            );
            logged.assert_replays(|_| {});
        }
    }

    #[test]
    fn completion_racing_steering_returns_once_and_carries_both_inputs_on_replay() {
        for completion_first in [true, false] {
            let (mut logged, batch) = logged_await_dispatch();
            park_indefinitely(&mut logged, &batch);
            if !completion_first {
                logged.steer(batch.run_id, b"steer");
                assert_eq!(
                    await_wake(logged.drive.state(), 91),
                    Some(AwaitOutcome::Interrupted)
                );
            }
            let id = PromiseId::new(WAIT_PROMISE_ID);
            let payload = BlobRef::from_bytes(b"ready");
            logged.admit(CoreAgentCommand::ResolvePromise {
                promise_id: id.clone(),
                resolution: crate::PromiseResolution::Resolved {
                    payload_ref: Some(payload.clone()),
                },
            });
            if completion_first {
                logged.steer(batch.run_id, b"steer");
            } else {
                let stale = unpark_tool_batch_command_with_claim(&batch, AwaitOutcome::Interrupted);
                let error = logged.drive.admit_command(stale, 92).unwrap_err();
                assert_eq!(rejection_of(error).kind, CommandRejectionKind::Conflict);
            }
            assert_eq!(
                await_wake(logged.drive.state(), 92),
                Some(AwaitOutcome::Terminal)
            );
            let command = unpark_tool_batch_command_with_claim(&batch, AwaitOutcome::Terminal);
            let action = logged.drive.admit_command(command, 92).unwrap();
            logged.commit(action);
            let next = logged.until_generate();
            assert_eq!(next.run_id, batch.run_id);
            assert_eq!(
                entry_labels(&next.request.context.entries),
                [
                    "input",
                    "call:call_timer",
                    "result:call_timer",
                    "call:call_wait",
                    "result:call_wait",
                    "steer"
                ]
            );
            assert_eq!(
                logged.drive.state().promises.promises[&id]
                    .payload_ref
                    .as_ref(),
                Some(&payload)
            );
            logged.assert_replays(|_| {});
        }
    }

    #[test]
    fn steering_cancelling_run_is_rejected() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let request = drive_until_generate(&mut drive);
        let cancel = drive
            .admit_command(
                CoreAgentCommand::CancelRun {
                    requested_by: None,
                    run_id: request.run_id,
                },
                30,
            )
            .expect("cancel");
        commit_action(&mut drive, cancel);
        let error = drive
            .admit_command(
                CoreAgentCommand::RequestRunSteering {
                    submission_id: crate::SubmissionId::new("steer-7"),
                    requested_by: None,
                    run_id: crate::RunId::new(1),
                    input: user_input(BlobRef::from_bytes(b"too late")),
                },
                31,
            )
            .expect_err("steering a cancelling run is rejected");
        let CoreAgentDriveError::Command(CommandError::Rejected(rejection)) = error else {
            panic!("expected command rejection, got: {error:?}");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::ActiveWork);
    }

    /// Cancelling a run whose generation is in flight resolves the
    /// open turn as `cancelled` in the harness itself — no grace turn, no
    /// `failed` record, and the runtime is never asked for work again. A late
    /// generation result for the abandoned turn is rejected.
    #[test]
    fn cancel_during_generation_cancels_turn_and_drains_to_cancelled() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let request = drive_until_generate(&mut drive);

        let cancel = drive
            .admit_command(
                CoreAgentCommand::CancelRun {
                    requested_by: None,
                    run_id: request.run_id,
                },
                30,
            )
            .expect("cancel");
        commit_action(&mut drive, cancel);
        assert_eq!(
            drive.state().runs.active.as_ref().expect("active").status,
            RunStatus::Cancelling
        );

        let cancel_turn = drive.next_action(31, 64).expect("next action");
        let entries = commit_action(&mut drive, cancel_turn);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::Turn(TurnEvent::Cancelled { turn_id, .. }) if turn_id == request.turn_id
        ));
        drain_to_idle(&mut drive, 32);

        assert!(drive.state().runs.active.is_none());
        let record = drive.state().runs.finished.last().expect("run record");
        assert_eq!(record.status, RunStatus::Cancelled);
        assert!(record.failure.is_none());

        let late = drive.resume_generation(
            LlmGenerationResult {
                run_id: request.run_id,
                turn_id: request.turn_id,
                status: LlmGenerationStatus::Succeeded,
                failure_ref: None,
                rejected_entry_ids: Vec::new(),
                context_entries: Vec::new(),
                facts: LlmGenerationFacts {
                    duration_ms: None,
                    provider_response_id: Some("resp-late".to_owned()),
                    finish: LlmFinish::Stop,
                    usage: None,
                    tool_calls: Vec::new(),
                    approval_requests: Vec::new(),
                    context_token_estimate: None,
                },
            },
            33,
        );
        assert!(
            late.is_err(),
            "late result for a cancelled turn must be rejected"
        );
    }

    /// Cancelling a run while a tool batch executes records every
    /// non-terminal call as cancelled with the well-known content and drains
    /// the run to `cancelled` without runtime involvement.
    #[test]
    fn cancel_during_tool_batch_cancels_pending_calls_and_drains_to_cancelled() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);

        let cancel = drive
            .admit_command(
                CoreAgentCommand::CancelRun {
                    requested_by: None,
                    run_id: request.run_id,
                },
                90,
            )
            .expect("cancel");
        commit_action(&mut drive, cancel);

        let cancel_calls = drive.next_action(91, 64).expect("next action");
        let entries = commit_action(&mut drive, cancel_calls);
        let CoreAgentEvent::Tool(ToolEvent::CallCompleted { result, .. }) = &entries[0].event
        else {
            panic!(
                "expected cancelled call completion, got {:?}",
                entries[0].event
            );
        };
        assert_eq!(result.call_id, request.calls[0].call_id);
        assert_eq!(result.status, ToolCallStatus::Cancelled);
        assert_eq!(result.error_ref, Some(crate::cancelled_tool_result_ref()));
        drain_to_idle(&mut drive, 92);

        assert!(drive.state().runs.active.is_none());
        let record = drive.state().runs.finished.last().expect("run record");
        assert_eq!(record.status, RunStatus::Cancelled);
        // The model-visible cancelled tool result is part of the context so
        // the next run's conversation stays well-formed.
        assert!(drive.state().context.entries.iter().any(|entry| matches!(
            &entry.kind,
            ContextEntryKind::ToolResult { call_id, is_error: true }
                if *call_id == request.calls[0].call_id
        )));

        let late = drive.resume_tool_batch(completed_tool_result(&request), 93);
        assert!(
            late.is_err(),
            "late result for a cancelled batch must be rejected"
        );
    }

    /// A cancel that lands after a tool-call turn completed but before
    /// its batch started still yields cancelled tool results for every call,
    /// so the conversation never carries tool calls without results.
    #[test]
    fn cancel_between_tool_call_turn_and_batch_start_records_cancelled_results() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        install_test_tool(&mut drive, "await");
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let request = drive_until_generate(&mut drive);
        let resumed = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: request.run_id,
                    turn_id: request.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: None,
                    rejected_entry_ids: Vec::new(),
                    context_entries: Vec::new(),
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: Some("resp-tool".to_owned()),
                        finish: LlmFinish::ToolCalls,
                        usage: None,
                        tool_calls: vec![ObservedToolCall {
                            call_id: crate::ToolCallId::new("call_wait"),
                            target: Some(ToolId::new("concurrency.await").into()),
                            tool_name: ToolName::new("await"),
                            provider_kind: None,
                            arguments_ref: BlobRef::from_bytes(br#"{"wait":true}"#),
                            native_call_ref: None,
                        }],
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                80,
            )
            .expect("resume generation");
        commit_action(&mut drive, resumed);
        assert!(
            drive
                .state()
                .runs
                .active
                .as_ref()
                .expect("active")
                .active_tool_batch_id
                .is_none()
        );

        let cancel = drive
            .admit_command(
                CoreAgentCommand::CancelRun {
                    requested_by: None,
                    run_id: request.run_id,
                },
                81,
            )
            .expect("cancel");
        commit_action(&mut drive, cancel);
        drain_to_idle(&mut drive, 82);

        assert!(drive.state().runs.active.is_none());
        let record = drive.state().runs.finished.last().expect("run record");
        assert_eq!(record.status, RunStatus::Cancelled);
        assert!(drive.state().context.entries.iter().any(|entry| matches!(
            &entry.kind,
            ContextEntryKind::ToolResult { call_id, is_error: true }
                if call_id.as_str() == "call_wait"
        )));
    }

    fn admit_logged(
        drive: &mut CoreAgentDrive,
        log: &mut Vec<CoreAgentEntry>,
        command: CoreAgentCommand,
    ) {
        let action = drive.admit_command(command, 20).expect("admit");
        log.extend(commit_action(drive, action));
    }

    /// Commit appends until the drive asks for something else.
    fn pump_logged(drive: &mut CoreAgentDrive, log: &mut Vec<CoreAgentEntry>) -> CoreAgentAction {
        for now in 200..400 {
            match drive.next_action(now, 64).expect("next action") {
                action @ CoreAgentAction::AppendEvents { .. } => {
                    log.extend(commit_action(drive, action));
                }
                other => return other,
            }
        }
        panic!("drive never left the append loop");
    }

    fn assert_log_replays_to(log: &[CoreAgentEntry], state: &CoreAgentState) {
        let mut replayed = CoreAgentState::new();
        for entry in log {
            crate::core::apply::apply_event(&mut replayed, entry).expect("log replays");
        }
        assert_eq!(&replayed, state);
    }

    fn steering_entries_in(entries: &[ContextEntry]) -> usize {
        entries
            .iter()
            .filter(|entry| matches!(entry.source, ContextEntrySource::Steering { .. }))
            .count()
    }

    /// Open a session, then stop with `Turn::Started` committed and `Turn::Planned`
    /// not and admit a steer. The hosted loop drains admissions at this boundary.
    fn steer_while_turn_is_only_started() -> (CoreAgentDrive, Vec<CoreAgentEntry>) {
        let mut drive = CoreAgentDrive::from_replayed(
            SessionId::new("session-steer-window"),
            CoreAgentState::new(),
        );
        let mut log = Vec::new();
        admit_logged(
            &mut drive,
            &mut log,
            CoreAgentCommand::OpenSession { config: config() },
        );
        let spec = test_tool_spec("fn_a");
        admit_logged(
            &mut drive,
            &mut log,
            CoreAgentCommand::ReplaceTools {
                expected_revision: None,
                tools: std::collections::BTreeMap::from([(spec.id.clone(), spec)]),
            },
        );
        admit_logged(
            &mut drive,
            &mut log,
            request_run_command(
                None,
                user_input(BlobRef::from_bytes(b"input")),
                run_config(),
            ),
        );
        for now in 100..120 {
            let started = drive.state().runs.active.as_ref().is_some_and(|run| {
                run.active_turn_id
                    .is_some_and(|turn_id| run.turns[&turn_id].status == crate::TurnStatus::Started)
            });
            if started {
                admit_logged(
                    &mut drive,
                    &mut log,
                    CoreAgentCommand::RequestRunSteering {
                        submission_id: crate::SubmissionId::new("steer-8"),
                        requested_by: None,
                        run_id: RunId::new(1),
                        input: user_input(BlobRef::from_bytes(b"steer")),
                    },
                );
                return (drive, log);
            }
            let action = drive.next_action(now, 64).expect("next action");
            log.extend(commit_action(&mut drive, action));
        }
        panic!("the turn never reached its started state");
    }

    fn expect_generation(action: CoreAgentAction) -> LlmGenerationRequest {
        let CoreAgentAction::GenerateLlm { request } = action else {
            panic!("expected a generation, got {action:?}");
        };
        request
    }

    #[test]
    fn steering_in_the_started_window_of_a_final_answer_extends_the_run_and_replays() {
        let (mut drive, mut log) = steer_while_turn_is_only_started();

        let first = expect_generation(pump_logged(&mut drive, &mut log));
        assert_eq!(steering_entries_in(&first.request.context.entries), 0);
        let steering = &drive.state().runs.active.as_ref().unwrap().steering[0];
        assert!(steering.entry_ids.is_empty());
        assert_eq!(
            steering.consumed_by_turn_id, None,
            "planning this turn must not consume a batch its request does not carry"
        );

        let action = drive
            .resume_generation(final_text_result(&first), 300)
            .expect("first answer");
        log.extend(commit_action(&mut drive, action));

        let second = expect_generation(pump_logged(&mut drive, &mut log));
        assert_eq!(
            second.run_id, first.run_id,
            "the run stays open for the steer"
        );
        assert_eq!(steering_entries_in(&second.request.context.entries), 1);
        assert_eq!(
            drive.state().runs.active.as_ref().unwrap().steering[0].consumed_by_turn_id,
            Some(second.turn_id)
        );

        let action = drive
            .resume_generation(final_text_result(&second), 301)
            .expect("second answer");
        log.extend(commit_action(&mut drive, action));
        assert!(matches!(
            pump_logged(&mut drive, &mut log),
            CoreAgentAction::Idle
        ));
        assert_eq!(drive.state().runs.finished[0].status, RunStatus::Completed);
        assert_eq!(steering_entries_in(&drive.state().context.entries), 1);
        assert_log_replays_to(&log, drive.state());
    }

    #[test]
    fn steering_in_the_started_window_of_a_tool_turn_stays_uncompactable_until_carried() {
        let (mut drive, mut log) = steer_while_turn_is_only_started();

        let first = expect_generation(pump_logged(&mut drive, &mut log));
        assert_eq!(steering_entries_in(&first.request.context.entries), 0);
        let action = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: first.run_id,
                    turn_id: first.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: None,
                    rejected_entry_ids: Vec::new(),
                    context_entries: Vec::new(),
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: Some("resp-tool".to_owned()),
                        finish: LlmFinish::ToolCalls,
                        usage: None,
                        tool_calls: vec![ObservedToolCall {
                            call_id: crate::ToolCallId::new("call_a"),
                            target: Some(ToolId::new("fn_a").into()),
                            tool_name: ToolName::new("fn_a"),
                            provider_kind: None,
                            arguments_ref: BlobRef::from_bytes(b"{}"),
                            native_call_ref: None,
                        }],
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                300,
            )
            .expect("tool turn");
        log.extend(commit_action(&mut drive, action));
        let CoreAgentAction::InvokeTools { request } = pump_logged(&mut drive, &mut log) else {
            panic!("expected the tool batch");
        };
        assert!(
            drive.state().runs.active.as_ref().unwrap().steering[0]
                .entry_ids
                .is_empty()
        );

        let action = drive
            .resume_tool_batch(completed_tool_result(&request), 301)
            .expect("tool result");
        log.extend(commit_action(&mut drive, action));

        // Materialized once the batch completed, but no request has carried it, so a
        // compaction planned now must stop short of it.
        for now in 302..310 {
            if !drive.state().runs.active.as_ref().unwrap().steering[0]
                .entry_ids
                .is_empty()
            {
                break;
            }
            let action = drive.next_action(now, 64).expect("next append");
            log.extend(commit_action(&mut drive, action));
        }
        let run = drive.state().runs.active.as_ref().unwrap();
        let steering_entry = run.steering[0].entry_ids[0];
        assert_eq!(run.steering[0].consumed_by_turn_id, None);
        assert!(
            !crate::core::components::context::standalone_prefix_ids(drive.state())
                .contains(&steering_entry)
        );

        let second = expect_generation(pump_logged(&mut drive, &mut log));
        assert_eq!(steering_entries_in(&second.request.context.entries), 1);
        assert_eq!(
            drive.state().runs.active.as_ref().unwrap().steering[0].consumed_by_turn_id,
            Some(second.turn_id)
        );
        assert_log_replays_to(&log, drive.state());
    }

    fn tool_call_generation(request: &LlmGenerationRequest) -> LlmGenerationResult {
        LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: Vec::new(),
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: Some("resp-tool".to_owned()),
                finish: LlmFinish::ToolCalls,
                usage: None,
                tool_calls: vec![ObservedToolCall {
                    call_id: crate::ToolCallId::new(format!("call_{}", request.turn_id)),
                    target: Some(ToolId::new("fn_a").into()),
                    tool_name: ToolName::new("fn_a"),
                    provider_kind: None,
                    arguments_ref: BlobRef::from_bytes(b"{}"),
                    native_call_ref: None,
                }],
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        }
    }

    fn steer_command(run_id: RunId) -> CoreAgentCommand {
        CoreAgentCommand::RequestRunSteering {
            submission_id: crate::SubmissionId::new("steer-9"),
            run_id,
            input: vec![message_input(
                ContextMessageRole::User,
                BlobRef::from_bytes(b"steer"),
            )],
            requested_by: None,
        }
    }

    // A host commits each activity's result before it admits anything that landed
    // with it, so the next plan never asks for the same work again. These walk that
    // order: result, then admission, then plan.

    #[test]
    fn a_steer_after_a_committed_answer_adds_a_turn_instead_of_repeating_one() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let answered = drive_until_generate(&mut drive);
        let resume = drive
            .resume_generation(final_text_result(&answered), 300)
            .expect("answer");
        commit_action(&mut drive, resume);

        let mut log = Vec::new();
        admit_logged(&mut drive, &mut log, steer_command(answered.run_id));
        let next = expect_generation(pump_logged(&mut drive, &mut log));

        assert_eq!(next.run_id, answered.run_id);
        assert_ne!(next.turn_id, answered.turn_id);
        assert_eq!(steering_entries_in(&next.request.context.entries), 1);
    }

    #[test]
    fn a_cancel_after_a_committed_answer_ends_the_run_without_generating_again() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let answered = drive_until_generate(&mut drive);
        let resume = drive
            .resume_generation(final_text_result(&answered), 300)
            .expect("answer");
        commit_action(&mut drive, resume);

        let mut log = Vec::new();
        admit_logged(
            &mut drive,
            &mut log,
            CoreAgentCommand::CancelRun {
                requested_by: None,
                run_id: answered.run_id,
            },
        );

        assert!(matches!(
            pump_logged(&mut drive, &mut log),
            CoreAgentAction::Idle
        ));
        assert!(drive.state().runs.active.is_none());
    }

    #[test]
    fn a_steer_after_a_committed_batch_result_never_dispatches_its_calls_again() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        let batch = drive_to_single_tool_invocation(&mut drive);
        let resume = drive
            .resume_tool_batch(completed_tool_result(&batch), 300)
            .expect("batch result");
        commit_action(&mut drive, resume);

        let mut log = Vec::new();
        admit_logged(&mut drive, &mut log, steer_command(batch.run_id));
        let next = expect_generation(pump_logged(&mut drive, &mut log));

        assert_ne!(next.turn_id, batch.turn_id);
        assert_eq!(steering_entries_in(&next.request.context.entries), 1);
    }

    #[test]
    fn a_stale_cancel_after_a_committed_compaction_does_not_compact_again() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session_with_config(&mut drive, standalone_compaction_config(None, Some(256)));
        upsert(
            &mut drive,
            "client.native",
            provider_opaque_input(BlobRef::from_bytes(b"native")),
            20,
        );
        let compact = drive
            .admit_command(CoreAgentCommand::CompactContext, 30)
            .expect("compact");
        commit_action(&mut drive, compact);
        let CoreAgentAction::CompactContext { request } =
            drive.next_action(31, 64).expect("next action")
        else {
            panic!("expected compaction");
        };
        let resume = drive
            .resume_context_compaction(
                ContextCompactionResult {
                    usage: None,
                    calls: 0,
                    session_id: request.session_id.clone(),
                    context_revision: request.request.context.context_revision,
                    status: ContextCompactionStatus::Failed,
                    failure_ref: Some(BlobRef::from_bytes(b"failure")),
                    context_entries: Vec::new(),
                },
                32,
            )
            .expect("compaction result");
        commit_action(&mut drive, resume);

        let stale = drive
            .admit_command(
                CoreAgentCommand::CancelRun {
                    requested_by: None,
                    run_id: RunId::new(99),
                },
                33,
            )
            .expect("a stale cancel is a no-op");

        assert!(!matches!(stale, CoreAgentAction::AppendEvents { .. }));
        assert!(matches!(
            drive.next_action(34, 64).expect("next action"),
            CoreAgentAction::Idle
        ));
    }

    /// Both toolset commands are refused with `ActiveWork` and nothing moves.
    fn assert_tools_frozen(drive: &mut CoreAgentDrive) {
        assert!(crate::tools_frozen(drive.state()));
        let revision = drive.state().tooling.revision;
        for command in [
            CoreAgentCommand::ReplaceTools {
                expected_revision: Some(revision),
                tools: std::collections::BTreeMap::new(),
            },
            CoreAgentCommand::PatchTools {
                expected_revision: Some(revision),
                patch: crate::ToolPatch {
                    upsert: vec![test_tool_spec("added")],
                    remove: Vec::new(),
                },
            },
        ] {
            assert!(matches!(
                drive.admit_command(command, 500),
                Err(CoreAgentDriveError::Command(CommandError::Rejected(rejection)))
                    if rejection.kind == CommandRejectionKind::ActiveWork
            ));
        }
    }

    #[test]
    fn tools_stay_frozen_from_turn_start_until_the_batch_ends_and_publish_at_the_next_boundary() {
        let mut drive = CoreAgentDrive::from_replayed(
            SessionId::new("session-tools-frozen"),
            CoreAgentState::new(),
        );
        let mut log = Vec::new();
        admit_logged(
            &mut drive,
            &mut log,
            CoreAgentCommand::OpenSession { config: config() },
        );
        let spec = test_tool_spec("fn_a");
        admit_logged(
            &mut drive,
            &mut log,
            CoreAgentCommand::ReplaceTools {
                expected_revision: None,
                tools: std::collections::BTreeMap::from([(spec.id.clone(), spec)]),
            },
        );
        assert!(!crate::tools_frozen(drive.state()), "no run");
        admit_logged(
            &mut drive,
            &mut log,
            request_run_command(
                None,
                user_input(BlobRef::from_bytes(b"input")),
                run_config(),
            ),
        );
        assert!(!crate::tools_frozen(drive.state()), "queued, no turn yet");

        // Generation in flight.
        let first = expect_generation(pump_logged(&mut drive, &mut log));
        assert_tools_frozen(&mut drive);

        // `Turn::Completed` has cleared the active turn but `BatchStarted` is not
        // appended yet: the window a published toolset used to wedge the planner in.
        let action = drive
            .resume_generation(tool_call_generation(&first), 300)
            .expect("tool turn");
        log.extend(commit_action(&mut drive, action));
        assert_eq!(
            drive.state().runs.active.as_ref().unwrap().active_turn_id,
            None
        );
        assert_tools_frozen(&mut drive);
        let CoreAgentAction::AppendEvents { .. } = drive.next_action(301, 64).unwrap() else {
            panic!("the planner still proposes the batch start");
        };

        // Batch open, with the toolset revision the turn was planned against.
        let CoreAgentAction::InvokeTools { request } = pump_logged(&mut drive, &mut log) else {
            panic!("expected the tool batch");
        };
        assert_tools_frozen(&mut drive);
        let action = drive
            .resume_tool_batch(completed_tool_result(&request), 302)
            .expect("tool result");
        log.extend(commit_action(&mut drive, action));

        // The batch has ended: the next boundary before the next turn starts.
        for now in 303..320 {
            if drive
                .state()
                .runs
                .active
                .as_ref()
                .unwrap()
                .active_tool_batch_id
                .is_none()
            {
                break;
            }
            let action = drive.next_action(now, 64).expect("next action");
            log.extend(commit_action(&mut drive, action));
        }
        assert!(!crate::tools_frozen(drive.state()));
        let revision = drive.state().tooling.revision;
        admit_logged(
            &mut drive,
            &mut log,
            CoreAgentCommand::PatchTools {
                expected_revision: Some(revision),
                patch: crate::ToolPatch {
                    upsert: vec![test_tool_spec("added")],
                    remove: Vec::new(),
                },
            },
        );

        // A second tool turn plans and starts its batch on the published revision.
        let second = expect_generation(pump_logged(&mut drive, &mut log));
        let action = drive
            .resume_generation(tool_call_generation(&second), 330)
            .expect("second tool turn");
        log.extend(commit_action(&mut drive, action));
        let CoreAgentAction::InvokeTools { request } = pump_logged(&mut drive, &mut log) else {
            panic!("expected the second tool batch");
        };
        assert_eq!(request.turn_id, second.turn_id);
        assert_log_replays_to(&log, drive.state());

        // A final answer leaves nothing to protect.
        let action = drive
            .resume_tool_batch(completed_tool_result(&request), 331)
            .expect("tool result");
        log.extend(commit_action(&mut drive, action));
        let third = expect_generation(pump_logged(&mut drive, &mut log));
        let action = drive
            .resume_generation(final_text_result(&third), 332)
            .expect("final answer");
        log.extend(commit_action(&mut drive, action));
        assert!(!crate::tools_frozen(drive.state()));
        assert!(matches!(
            pump_logged(&mut drive, &mut log),
            CoreAgentAction::Idle
        ));
        assert_log_replays_to(&log, drive.state());
    }

    #[test]
    fn tools_stay_frozen_while_a_batch_is_parked_until_it_completes() {
        let mut drive = CoreAgentDrive::from_replayed(
            SessionId::new("session-tools-parked"),
            CoreAgentState::new(),
        );
        let request = drive_to_single_tool_invocation(&mut drive);
        let parked = park_on_wait_promise(&mut drive, &request);
        let action = drive
            .resume_tool_batch_outcome(parked, 90)
            .expect("park the batch");
        commit_action(&mut drive, action);
        assert_eq!(
            drive.state().runs.active.as_ref().unwrap().status,
            RunStatus::Parked
        );
        assert_tools_frozen(&mut drive);

        let action = drive
            .admit_command(unpark_tool_batch_command(&request), 92)
            .expect("resume");
        commit_action(&mut drive, action);
        assert_tools_frozen(&mut drive);
        drive_until_generate(&mut drive);
        assert_tools_frozen(&mut drive);
    }

    /// Steering admitted during a run's final turn is not lost: the run
    /// gets one more turn whose request carries the steering, and only then
    /// completes.
    #[test]
    fn unconsumed_steering_extends_run_by_one_turn_after_final_output() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        open_session(&mut drive);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let first = drive_until_generate(&mut drive);

        let steering = drive
            .admit_command(
                CoreAgentCommand::RequestRunSteering {
                    submission_id: crate::SubmissionId::new("steer-10"),
                    requested_by: None,
                    run_id: crate::RunId::new(1),
                    input: user_input(BlobRef::from_bytes(b"late steering")),
                },
                30,
            )
            .expect("steer");
        commit_action(&mut drive, steering);

        let final_output = |turn: &LlmGenerationRequest, text: &[u8]| LlmGenerationResult {
            run_id: turn.run_id,
            turn_id: turn.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: vec![ContextEntryInput {
                kind: ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant,
                },
                content: crate::ContentRef::text(BlobRef::from_bytes(text)),
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: None,
                finish: LlmFinish::Stop,
                usage: None,
                tool_calls: Vec::new(),
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        };
        let completed = drive
            .resume_generation(final_output(&first, b"first answer"), 31)
            .expect("first final");
        commit_action(&mut drive, completed);

        // Not terminal: a second turn is planned and its request carries
        // the steering entry.
        let second = drive_until_generate(&mut drive);
        assert_eq!(second.run_id, first.run_id);
        assert_ne!(second.turn_id, first.turn_id);
        assert_eq!(
            second
                .request
                .context
                .entries
                .iter()
                .filter(|entry| matches!(entry.source, ContextEntrySource::Steering { .. }))
                .count(),
            1
        );
        let active = drive.state().runs.active.as_ref().expect("active");
        assert_eq!(active.steering[0].consumed_by_turn_id, Some(second.turn_id));

        let completed = drive
            .resume_generation(final_output(&second, b"second answer"), 32)
            .expect("second final");
        commit_action(&mut drive, completed);
        drain_to_idle(&mut drive, 33);
        assert!(drive.state().runs.active.is_none());
        assert_eq!(
            drive.state().runs.finished.last().expect("record").status,
            RunStatus::Completed
        );
    }

    #[test]
    fn drive_emits_append_action_after_command_admission() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());

        let action = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("admit command");

        assert!(matches!(action, CoreAgentAction::AppendEvents { .. }));
        assert_eq!(drive.state().lifecycle.status, CoreAgentStatus::New);
    }

    #[test]
    fn drive_applies_only_committed_appended_entries() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let action = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("admit command");

        assert_eq!(drive.state().lifecycle.status, CoreAgentStatus::New);
        let entries = commit_action(&mut drive, action);

        assert_eq!(entries.len(), 1);
        assert_eq!(drive.state().lifecycle.status, CoreAgentStatus::Open);
    }

    #[test]
    fn replace_session_config_updates_full_config_snapshot() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        commit_action(&mut drive, open);

        let mut next = config();
        next.generation.max_output_tokens = Some(2048);
        let action = drive
            .admit_command(
                CoreAgentCommand::ReplaceSessionConfig {
                    expected_revision: Some(0),
                    config: next,
                },
                20,
            )
            .expect("replace config");
        commit_action(&mut drive, action);

        let config = drive
            .state()
            .lifecycle
            .config
            .as_ref()
            .expect("session config");
        assert_eq!(drive.state().lifecycle.config_revision, 1);
        assert_eq!(config.generation.max_output_tokens, Some(2048));
    }

    #[test]
    fn replace_session_config_preserves_declared_workflow_tool_bindings() {
        let session_id = SessionId::new("session-declared");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let receiver = WorkflowEndpointRef {
            workflow_id: "work/controller-1".to_owned(),
            workflow_kind: "agent_work".to_owned(),
        };
        let open = drive
            .admit_command(
                CoreAgentCommand::OpenDeclaredSession {
                    config: config(),
                    session_universe_id: uuid::Uuid::from_u128(7),
                    workflow_tools: crate::DeclaredSessionWorkflowTools::v1(
                        Some(receiver.clone()),
                        vec![crate::WorkflowToolDeclaration::new(
                            WorkflowToolDefinition {
                                workflow_tool_id: WorkflowToolId::new("work-report"),
                                schema_revision: 1,
                                semantic_type: "lightspeed.work.report.v1".to_owned(),
                                tool: test_tool_spec("work_report"),
                            },
                            crate::WorkflowToolTarget::Bound {
                                receiver,
                                dispatch: crate::BoundWorkflowToolDispatch::Pull,
                            },
                            crate::WorkflowToolCompletion::Accepted,
                        )],
                    ),
                },
                10,
            )
            .expect("open declared session");
        commit_action(&mut drive, open);
        let declared_bindings = drive.state().workflow_tools.clone();

        let mut next = config();
        next.generation.max_output_tokens = Some(2048);
        let replace = drive
            .admit_command(
                CoreAgentCommand::ReplaceSessionConfig {
                    expected_revision: Some(0),
                    config: next,
                },
                20,
            )
            .expect("replace public session config");
        commit_action(&mut drive, replace);

        assert_eq!(drive.state().lifecycle.config_revision, 1);
        assert_eq!(drive.state().workflow_tools, declared_bindings);
    }

    #[test]
    fn replace_session_config_with_identical_document_is_a_noop() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        commit_action(&mut drive, open);

        let action = drive
            .admit_command(
                CoreAgentCommand::ReplaceSessionConfig {
                    expected_revision: Some(0),
                    config: config(),
                },
                20,
            )
            .expect("identical replace admits as no-op");

        assert!(matches!(action, CoreAgentAction::Idle));
        assert_eq!(drive.state().lifecycle.config_revision, 0);
    }

    #[test]
    fn request_run_rejects_specific_tool_choice_for_missing_tool() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        commit_action(&mut drive, open);
        let mut run_config = run_config();
        run_config.tool_choice = Some(ToolChoice::Specific {
            tool_id: ToolId::new("missing_tool"),
        });

        let error = drive
            .admit_command(
                request_run_command(None, user_input(BlobRef::from_bytes(b"input")), run_config),
                20,
            )
            .expect_err("run must reject missing specific tool choice");

        let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error else {
            panic!("expected rejected command");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
    }

    #[test]
    fn replace_session_config_rejects_queued_work() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        commit_action(&mut drive, open);
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        commit_action(&mut drive, request);

        let error = drive
            .admit_command(
                CoreAgentCommand::ReplaceSessionConfig {
                    expected_revision: Some(0),
                    config: config(),
                },
                30,
            )
            .expect_err("replace must reject queued work");

        let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error else {
            panic!("expected rejected command");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::ActiveWork);
    }

    #[test]
    fn drive_emits_llm_action_after_planned_generation_events_are_committed() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        commit_action(&mut drive, open);
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        commit_action(&mut drive, request);

        for observed_at_ms in 21..40 {
            let action = drive.next_action(observed_at_ms, 32).expect("next action");
            if let CoreAgentAction::GenerateLlm { request } = action {
                assert_eq!(request.session_id, session_id);
                return;
            }
            commit_action(&mut drive, action);
        }
        panic!("drive did not emit an LLM action");
    }

    #[test]
    fn unbounded_drive_ignores_the_explicit_runner_step_counter() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        commit_action(&mut drive, open);
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        commit_action(&mut drive, request);

        drive.steps_taken = 128;
        assert_eq!(
            drive.next_action(21, 128).expect("bounded next action"),
            CoreAgentAction::StepLimitReached
        );
        assert!(matches!(
            drive
                .next_action_unbounded(21)
                .expect("unbounded next action"),
            CoreAgentAction::AppendEvents { .. }
        ));
    }

    #[test]
    fn drive_resumes_llm_result_into_append_action() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        commit_action(&mut drive, open);
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        commit_action(&mut drive, request);
        loop {
            let action = drive.next_action(21, 8).expect("next");
            if let CoreAgentAction::GenerateLlm { request } = action {
                let result = LlmGenerationResult {
                    run_id: request.run_id,
                    turn_id: request.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: None,
                    rejected_entry_ids: Vec::new(),
                    context_entries: vec![ContextEntryInput {
                        kind: ContextEntryKind::Message {
                            role: ContextMessageRole::Assistant,
                        },
                        content: crate::ContentRef {
                            content_ref: BlobRef::from_bytes(b"assistant output"),
                            media_type: None,
                            provider_kind: None,
                        },
                        preview: None,
                        origin: None,
                        provenance_ref: None,
                        token_estimate: None,
                    }],
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: Some("resp-1".to_owned()),
                        finish: LlmFinish::Stop,
                        usage: None,
                        tool_calls: Vec::new(),
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                };
                let resumed = drive
                    .resume_generation(result, 30)
                    .expect("resume generation");
                assert!(matches!(resumed, CoreAgentAction::AppendEvents { .. }));
                break;
            }
            commit_action(&mut drive, action);
        }
    }

    /// A response the adapter could not read ends as a failed generation that
    /// still carries what it cost. The run fails as a model failure with the
    /// adapter's text, the turn adds nothing to context, and the session serves
    /// the next run.
    #[test]
    fn a_failed_generation_with_usage_fails_the_run_and_keeps_the_usage() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let mut log = Vec::new();
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        log.extend(commit_action(&mut drive, open));
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        log.extend(commit_action(&mut drive, request));
        let llm_request = loop {
            let action = drive.next_action(21, 8).expect("next");
            if let CoreAgentAction::GenerateLlm { request } = action {
                break request;
            }
            log.extend(commit_action(&mut drive, action));
        };
        let context_before = drive.state().context.entries.len();
        let failure_ref = BlobRef::from_bytes(b"invalid provider response: bad tool name");
        let resumed = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: llm_request.run_id,
                    turn_id: llm_request.turn_id,
                    status: LlmGenerationStatus::Failed,
                    failure_ref: Some(failure_ref.clone()),
                    rejected_entry_ids: Vec::new(),
                    context_entries: Vec::new(),
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: Some("chatcmpl_bad".to_owned()),
                        finish: LlmFinish::Failed,
                        usage: Some(crate::LlmUsage {
                            input_tokens: Some(40),
                            output_tokens: Some(5),
                            total_tokens: Some(45),
                            reasoning_tokens: None,
                            cached_input_tokens: None,
                            cache_write_input_tokens: None,
                            cache_miss_input_tokens: None,
                        }),
                        tool_calls: Vec::new(),
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                30,
            )
            .expect("resume failed generation");
        log.extend(commit_action(&mut drive, resumed));
        let fail_run = drive.next_action(31, 8).expect("fail run");
        log.extend(commit_action(&mut drive, fail_run));

        let completed = drive.state().runs.finished.last().expect("completed run");
        assert_eq!(completed.status, RunStatus::Failed);
        let failure = completed.failure.as_ref().expect("run failure");
        assert_eq!(failure.kind, RunFailureKind::ModelFailure);
        assert_eq!(failure.message_ref.as_ref(), Some(&failure_ref));
        assert_eq!(
            completed
                .usage
                .as_ref()
                .and_then(|usage| usage.total_tokens),
            Some(45)
        );
        assert_eq!(drive.state().context.entries.len(), context_before);
        assert_log_replays_to(&log, drive.state());

        let next = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"next input")),
                    run_config(),
                ),
                40,
            )
            .expect("the session takes another run");
        log.extend(commit_action(&mut drive, next));
        let next = pump_logged(&mut drive, &mut log);
        assert!(
            matches!(next, CoreAgentAction::GenerateLlm { .. }),
            "{next:?}"
        );
    }

    /// A provider content filter (an Anthropic `refusal`, an OpenAI
    /// `content_filter` stop) fails the run like a model failure instead of
    /// completing it with an empty answer; the adapter's failure text rides
    /// along as the run failure message.
    /// An output-cap cut-off fails the run like a model failure, but the
    /// partial text the adapter kept is still applied to the context so the
    /// user sees what was produced before the cut.
    #[test]
    fn length_finish_fails_the_run_as_truncated_but_keeps_partial_output() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        commit_action(&mut drive, open);
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        commit_action(&mut drive, request);

        let llm_request = loop {
            let action = drive.next_action(21, 8).expect("next");
            if let CoreAgentAction::GenerateLlm { request } = action {
                break request;
            }
            commit_action(&mut drive, action);
        };
        let partial_ref = BlobRef::from_bytes(b"The bicycle was");
        let failure_ref = BlobRef::from_bytes(b"cut off at max output tokens 48");
        let resumed = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: llm_request.run_id,
                    turn_id: llm_request.turn_id,
                    status: LlmGenerationStatus::Failed,
                    failure_ref: Some(failure_ref.clone()),
                    rejected_entry_ids: Vec::new(),
                    context_entries: vec![message_input(
                        ContextMessageRole::Assistant,
                        partial_ref.clone(),
                    )],
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: Some("msg_cut".to_owned()),
                        finish: LlmFinish::Length,
                        usage: None,
                        tool_calls: Vec::new(),
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                30,
            )
            .expect("resume truncated generation");
        commit_action(&mut drive, resumed);

        let fail_run = drive.next_action(31, 8).expect("fail run");
        let entries = commit_action(&mut drive, fail_run);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::Run(crate::RunEvent::Failed { .. })
        ));
        let completed = drive.state().runs.finished.last().expect("completed run");
        assert_eq!(completed.status, RunStatus::Failed);
        let failure = completed.failure.as_ref().expect("run failure");
        assert_eq!(failure.kind, RunFailureKind::OutputTruncated);
        assert_eq!(failure.message_ref.as_ref(), Some(&failure_ref));
        assert!(
            drive
                .state()
                .context
                .entries
                .iter()
                .any(|entry| entry.content.content_ref == partial_ref),
            "the partial text must stay in the active context: {:?}",
            drive.state().context.entries
        );
        assert!(matches!(
            drive.next_action(32, 8).expect("next"),
            CoreAgentAction::Idle
        ));
    }

    #[test]
    fn content_filter_finish_fails_the_run_as_filtered() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        commit_action(&mut drive, open);
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        commit_action(&mut drive, request);

        let llm_request = loop {
            let action = drive.next_action(21, 8).expect("next");
            if let CoreAgentAction::GenerateLlm { request } = action {
                break request;
            }
            commit_action(&mut drive, action);
        };
        let failure_ref = BlobRef::from_bytes(b"provider refused (category: cyber)");
        let resumed = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: llm_request.run_id,
                    turn_id: llm_request.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: Some(failure_ref.clone()),
                    rejected_entry_ids: Vec::new(),
                    context_entries: Vec::new(),
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: Some("msg_refused".to_owned()),
                        finish: LlmFinish::ContentFilter,
                        usage: None,
                        tool_calls: Vec::new(),
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                30,
            )
            .expect("resume content-filtered generation");
        commit_action(&mut drive, resumed);

        let fail_run = drive.next_action(31, 8).expect("fail run");
        let entries = commit_action(&mut drive, fail_run);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::Run(crate::RunEvent::Failed { .. })
        ));
        assert!(drive.state().runs.active.is_none());
        let completed = drive.state().runs.finished.last().expect("completed run");
        assert_eq!(completed.status, RunStatus::Failed);
        let failure = completed.failure.as_ref().expect("run failure");
        assert_eq!(failure.kind, RunFailureKind::ContentFiltered);
        assert_eq!(failure.message_ref.as_ref(), Some(&failure_ref));
        assert!(matches!(
            drive.next_action(32, 8).expect("next"),
            CoreAgentAction::Idle
        ));
    }

    fn text_input(kind: ContextEntryKind, text: &[u8]) -> ContextEntryInput {
        ContextEntryInput {
            kind,
            content: crate::ContentRef::text(BlobRef::from_bytes(text)),
            preview: Some(String::from_utf8_lossy(text).into_owned()),
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        }
    }

    fn replace_entries(
        drive: &mut CoreAgentDrive,
        entries: Vec<(ContextEntryId, ContextEntryInput)>,
        now: u64,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        drive.admit_command(
            CoreAgentCommand::ReplaceContextEntries {
                expected_revision: None,
                entries: entries.into_iter().collect(),
            },
            now,
        )
    }

    /// One completed run: user input, then an assistant answer.
    fn drive_with_completed_run(session_id: SessionId) -> (CoreAgentDrive, Vec<CoreAgentEntry>) {
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let mut entries = Vec::new();
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        entries.extend(commit_action(&mut drive, open));
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        entries.extend(commit_action(&mut drive, request));
        let llm_request = loop {
            let action = drive.next_action(21, 8).expect("next");
            if let CoreAgentAction::GenerateLlm { request } = action {
                break request;
            }
            entries.extend(commit_action(&mut drive, action));
        };
        let resumed = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: llm_request.run_id,
                    turn_id: llm_request.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: None,
                    rejected_entry_ids: Vec::new(),
                    context_entries: vec![message_input(
                        ContextMessageRole::Assistant,
                        BlobRef::from_bytes(b"answer"),
                    )],
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: None,
                        finish: LlmFinish::Stop,
                        usage: None,
                        tool_calls: Vec::new(),
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                30,
            )
            .expect("resume generation");
        entries.extend(commit_action(&mut drive, resumed));
        loop {
            let action = drive.next_action(31, 8).expect("next");
            if matches!(action, CoreAgentAction::Idle) {
                break;
            }
            entries.extend(commit_action(&mut drive, action));
        }
        assert!(drive.state().runs.active.is_none());
        (drive, entries)
    }

    #[test]
    fn entry_replacement_swaps_content_in_place_and_replays() {
        let session_id = SessionId::new("session-replace");
        let (mut drive, mut entries) = drive_with_completed_run(session_id.clone());
        let before = drive.state().context.entries.clone();
        let user = ContextEntryKind::Message {
            role: ContextMessageRole::User,
        };
        let input = before
            .iter()
            .find(|entry| entry.kind == user)
            .expect("user input entry")
            .clone();
        let revision = drive.state().context.revision;
        let replacement = text_input(user, b"[message removed by operator]");

        let action = replace_entries(&mut drive, vec![(input.entry_id, replacement.clone())], 40)
            .expect("replace");
        entries.extend(commit_action(&mut drive, action));

        let after = &drive.state().context.entries;
        assert_eq!(
            after.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(),
            before
                .iter()
                .map(|entry| entry.entry_id)
                .collect::<Vec<_>>(),
            "ids and order are unchanged"
        );
        let replaced = after
            .iter()
            .find(|entry| entry.entry_id == input.entry_id)
            .expect("replaced entry");
        assert_eq!(replaced.content, replacement.content);
        assert_eq!(replaced.preview, replacement.preview);
        assert_eq!(replaced.source, input.source);
        assert_eq!(drive.state().context.revision, revision + 1);

        // A retry, and an entry no longer active, are no-ops.
        let retry = replace_entries(
            &mut drive,
            vec![
                (input.entry_id, replacement),
                (ContextEntryId::new(999), text_input(input.kind, b"[gone]")),
            ],
            50,
        )
        .expect("retry");
        assert!(
            !matches!(retry, CoreAgentAction::AppendEvents { .. }),
            "{retry:?}"
        );

        let mut replayed = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        replayed
            .resume_appended(
                entries
                    .iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .expect("replay");
        assert_eq!(replayed.state(), drive.state());
    }

    #[test]
    fn entry_replacement_rejects_assistant_output_and_changed_kinds() {
        let (mut drive, _) = drive_with_completed_run(SessionId::new("session-replace-reject"));
        let assistant_kind = ContextEntryKind::Message {
            role: ContextMessageRole::Assistant,
        };
        let assistant = drive
            .state()
            .context
            .entries
            .iter()
            .find(|entry| entry.kind == assistant_kind)
            .expect("assistant entry")
            .entry_id;
        let user = drive.state().context.entries[0].entry_id;

        for (entry_id, input) in [
            (assistant, text_input(assistant_kind.clone(), b"[forged]")),
            (
                user,
                text_input(assistant_kind, b"[now an assistant message]"),
            ),
        ] {
            let error = replace_entries(&mut drive, vec![(entry_id, input)], 40)
                .expect_err("replacement must be rejected");
            let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error
            else {
                panic!("expected rejected command");
            };
            assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
        }
    }

    #[test]
    fn entry_replacement_is_refused_while_a_run_is_active() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-active"), CoreAgentState::new());
        open_session(&mut drive);
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        commit_action(&mut drive, request);
        while drive.state().runs.active.is_none() {
            let action = drive.next_action(21, 1).expect("start run");
            commit_action(&mut drive, action);
        }

        let user = ContextEntryKind::Message {
            role: ContextMessageRole::User,
        };
        let error = replace_entries(
            &mut drive,
            vec![(ContextEntryId::new(1), text_input(user, b"[x]"))],
            21,
        )
        .expect_err("active run blocks replacement");
        let CoreAgentDriveError::Command(crate::CommandError::Rejected(rejection)) = error else {
            panic!("expected rejected command");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::ActiveWork);
    }

    #[test]
    fn rejected_generation_fails_run_as_request_rejected_and_replays() {
        let session_id = SessionId::new("session-rejected");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let mut entries = Vec::new();
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        entries.extend(commit_action(&mut drive, open));
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        entries.extend(commit_action(&mut drive, request));
        let llm_request = loop {
            let action = drive.next_action(21, 8).expect("next");
            if let CoreAgentAction::GenerateLlm { request } = action {
                break request;
            }
            entries.extend(commit_action(&mut drive, action));
        };

        let failure_ref = BlobRef::from_bytes(b"messages.3.content.1: image exceeds 2000 px");
        let resumed = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: llm_request.run_id,
                    turn_id: llm_request.turn_id,
                    status: LlmGenerationStatus::Rejected,
                    failure_ref: Some(failure_ref.clone()),
                    rejected_entry_ids: Vec::new(),
                    context_entries: Vec::new(),
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: None,
                        finish: LlmFinish::Failed,
                        usage: None,
                        tool_calls: Vec::new(),
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                30,
            )
            .expect("resume rejected generation");
        entries.extend(commit_action(&mut drive, resumed));
        // The rejected input leaves the context in an append of its own, and the
        // run fails on the next.
        let withdraw = drive.next_action(31, 8).expect("withdraw input");
        let withdrawn = commit_action(&mut drive, withdraw);
        assert!(matches!(
            withdrawn.as_slice(),
            [CoreAgentEntry {
                event: CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                    reason: ContextRemovalReason::InputRejected,
                    ..
                }),
                ..
            }]
        ));
        assert!(drive.state().runs.active.is_some());
        assert!(drive.state().context.entries.is_empty());
        entries.extend(withdrawn);
        let fail_run = drive.next_action(31, 8).expect("fail run");
        entries.extend(commit_action(&mut drive, fail_run));

        let completed = drive.state().runs.finished.last().expect("completed run");
        assert_eq!(completed.status, RunStatus::Failed);
        let failure = completed.failure.as_ref().expect("run failure");
        assert_eq!(failure.kind, RunFailureKind::RequestRejected);
        assert_eq!(failure.message_ref.as_ref(), Some(&failure_ref));
        assert!(matches!(
            drive.next_action(32, 8).expect("next"),
            CoreAgentAction::Idle
        ));

        let mut replayed = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        replayed
            .resume_appended(
                entries
                    .iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .expect("replay");
        assert_eq!(replayed.state(), drive.state());
    }

    #[test]
    fn failed_generation_fails_run_without_starting_another_turn() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let open = drive
            .admit_command(CoreAgentCommand::OpenSession { config: config() }, 10)
            .expect("open");
        commit_action(&mut drive, open);
        let request = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    run_config(),
                ),
                20,
            )
            .expect("request run");
        commit_action(&mut drive, request);

        let llm_request = loop {
            let action = drive.next_action(21, 8).expect("next");
            if let CoreAgentAction::GenerateLlm { request } = action {
                break request;
            }
            commit_action(&mut drive, action);
        };
        let failure_ref = BlobRef::from_bytes(b"model failed");
        let resumed = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: llm_request.run_id,
                    turn_id: llm_request.turn_id,
                    status: LlmGenerationStatus::Failed,
                    failure_ref: Some(failure_ref.clone()),
                    rejected_entry_ids: Vec::new(),
                    context_entries: Vec::new(),
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: None,
                        finish: LlmFinish::Failed,
                        usage: None,
                        tool_calls: Vec::new(),
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                30,
            )
            .expect("resume failed generation");
        commit_action(&mut drive, resumed);

        let fail_run = drive.next_action(31, 8).expect("fail run");
        let entries = commit_action(&mut drive, fail_run);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::Run(crate::RunEvent::Failed { .. })
        ));
        assert!(drive.state().runs.active.is_none());
        let completed = drive.state().runs.finished.last().expect("completed run");
        assert_eq!(completed.status, RunStatus::Failed);
        let failure = completed.failure.as_ref().expect("run failure");
        assert_eq!(failure.kind, RunFailureKind::ModelFailure);
        assert_eq!(failure.message_ref.as_ref(), Some(&failure_ref));

        assert!(matches!(
            drive.next_action(32, 8).expect("next"),
            CoreAgentAction::Idle
        ));
    }

    #[test]
    fn parked_tool_batch_does_not_reemit_invocation_at_next_action() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);

        let parked = park_on_wait_promise(&mut drive, &request);
        let parked = drive
            .resume_tool_batch_outcome(parked, 90)
            .expect("park tool batch");
        let entries = commit_action(&mut drive, parked);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::Tool(ToolEvent::BatchParked { .. })
        ));

        let active_run = drive.state().runs.active.as_ref().expect("active run");
        assert_eq!(
            active_run
                .parked_tool_batch
                .as_ref()
                .expect("parked await")
                .batch_id,
            request.batch_id
        );
        let batch = active_run
            .tool_batches
            .get(&request.batch_id)
            .expect("active tool batch");
        assert_eq!(batch.calls[0].status, ToolCallStatus::Pending);

        assert!(matches!(
            drive.next_action(91, 64).expect("next action"),
            CoreAgentAction::Idle
        ));
    }

    #[test]
    fn await_over_resolved_promise_parks_then_wakes_terminal() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let promise_id = crate::PromiseId::new("promise_1");
        drive.state.promises.promises.insert(
            promise_id.clone(),
            crate::Promise {
                promise_id: promise_id.clone(),
                source: crate::PromiseSource::Timer { fire_at_ms: 1 },
                scope: crate::PromiseScope::Run {
                    run_id: request.run_id,
                },
                ownership: crate::PromiseOwnership::Model,
                status: crate::PromiseStatus::Resolved,
                payload_ref: Some(BlobRef::from_bytes(b"resolved output")),
                error_ref: None,
                deadline_at_ms: None,
            },
        );

        let parked = drive
            .resume_tool_batch_outcome(
                parked_await_outcome_with_spec(
                    &request,
                    AwaitSpec {
                        promise_ids: vec![promise_id],
                        mode: AwaitMode::All,
                        deadline_at_ms: None,
                    },
                ),
                90,
            )
            .expect("park resolved await");
        commit_action(&mut drive, parked);

        assert_eq!(await_wake(drive.state(), 91), Some(AwaitOutcome::Terminal));
        let metadata = crate::Attachment::File(crate::FileAttachment::new(
            BlobRef::from_bytes(b"asset"),
            "asset.txt".into(),
            None,
        ));
        let mut command = unpark_tool_batch_command_with_claim(&request, AwaitOutcome::Terminal);
        if let CoreAgentCommand::UnparkToolBatch(UnparkToolBatchCommand {
            output: ToolBatchUnparkOutput::AwaitTool { attachments, .. },
            ..
        }) = &mut command
        {
            attachments.push(metadata.clone());
        }
        let mut replayed =
            CoreAgentDrive::from_replayed(drive.session_id().clone(), drive.state().clone());
        let resumed = drive
            .admit_command(command, 91)
            .expect("unpark terminal await");
        let entries = commit_action(&mut drive, resumed);
        assert!(entries.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Tool(ToolEvent::BatchUnparked { .. })
        )));
        let result_ref = BlobRef::from_bytes(b"await output");
        let result = entries
            .iter()
            .find_map(|entry| match &entry.event {
                CoreAgentEvent::Tool(ToolEvent::CallCompleted { result, .. }) => Some(result),
                _ => None,
            })
            .expect("await call completion");
        assert_eq!(result.attachments, vec![metadata]);
        assert_eq!(result.output_ref.as_ref(), Some(&result_ref));
        assert_eq!(result.model_visible_context_entries.len(), 1);
        assert!(matches!(
            result.model_visible_context_entries[0].kind,
            ContextEntryKind::ToolResult { .. }
        ));
        assert_eq!(
            result.model_visible_context_entries[0].content.content_ref,
            result_ref
        );
        assert!(
            drive
                .state()
                .runs
                .active
                .as_ref()
                .expect("active run")
                .parked_tool_batch
                .is_none()
        );
        replayed
            .resume_appended(
                entries
                    .iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .unwrap();
        assert_eq!(replayed.state(), drive.state());
    }

    #[test]
    fn zero_timeout_await_parks_then_wakes_timeout() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let promise_id = crate::PromiseId::new("promise_1");
        drive.state.promises.promises.insert(
            promise_id.clone(),
            crate::Promise {
                promise_id: promise_id.clone(),
                source: crate::PromiseSource::Timer { fire_at_ms: 1_000 },
                scope: crate::PromiseScope::Run {
                    run_id: request.run_id,
                },
                ownership: crate::PromiseOwnership::Model,
                status: crate::PromiseStatus::Pending,
                payload_ref: None,
                error_ref: None,
                deadline_at_ms: None,
            },
        );

        let parked = drive
            .resume_tool_batch_outcome(
                parked_await_outcome_with_spec(
                    &request,
                    AwaitSpec {
                        promise_ids: vec![promise_id],
                        mode: AwaitMode::All,
                        deadline_at_ms: Some(90),
                    },
                ),
                90,
            )
            .expect("park zero-timeout await");
        commit_action(&mut drive, parked);

        assert_eq!(await_wake(drive.state(), 89), None);
        assert_eq!(await_wake(drive.state(), 90), Some(AwaitOutcome::Timeout));
    }

    #[test]
    fn unknown_promise_await_fails_without_parking() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let parked = drive
            .resume_tool_batch_outcome(
                parked_await_outcome_with_spec(
                    &request,
                    AwaitSpec {
                        promise_ids: vec![crate::PromiseId::new("promise_99")],
                        mode: AwaitMode::All,
                        deadline_at_ms: None,
                    },
                ),
                90,
            )
            .expect("unknown promise await returns failed tool result");
        let entries = commit_action(&mut drive, parked);

        assert!(entries.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Tool(ToolEvent::CallCompleted { .. })
        )));
        assert!(!entries.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Tool(ToolEvent::BatchParked { .. })
        )));
        let active_run = drive.state().runs.active.as_ref().expect("active run");
        assert!(active_run.parked_tool_batch.is_none());
        let batch = active_run
            .tool_batches
            .get(&request.batch_id)
            .expect("active tool batch");
        assert_eq!(batch.calls[0].status, ToolCallStatus::Failed);
    }

    #[test]
    fn unpark_command_clears_parked_batch_and_is_retry_safe() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let parked = park_on_wait_promise(&mut drive, &request);
        let parked = drive
            .resume_tool_batch_outcome(parked, 90)
            .expect("park tool batch");
        commit_action(&mut drive, parked);

        let resumed = drive
            .admit_command(unpark_tool_batch_command(&request), 91)
            .expect("unpark command");
        let entries = commit_action(&mut drive, resumed);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::Tool(ToolEvent::BatchUnparked { .. })
        ));
        assert!(matches!(
            entries[1].event,
            CoreAgentEvent::Tool(ToolEvent::CallCompleted { .. })
        ));

        let active_run = drive.state().runs.active.as_ref().expect("active run");
        let batch = active_run
            .tool_batches
            .get(&request.batch_id)
            .expect("active tool batch");
        assert!(active_run.parked_tool_batch.is_none());
        assert_eq!(batch.calls[0].status, ToolCallStatus::Succeeded);

        let duplicate = drive
            .admit_command(unpark_tool_batch_command(&request), 92)
            .expect("duplicate unpark command");
        assert!(
            !matches!(duplicate, CoreAgentAction::AppendEvents { .. }),
            "duplicate unpark must not append events: {duplicate:?}"
        );

        let completed = drive.next_action(93, 64).expect("complete batch");
        let entries = commit_action(&mut drive, completed);
        assert!(entries.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Tool(ToolEvent::BatchCompleted { .. })
        )));
        let active_run = drive.state().runs.active.as_ref().expect("active run");
        assert!(!active_run.tool_batches.contains_key(&request.batch_id));
        assert!(
            active_run
                .completed_tool_batches
                .contains_key(&request.batch_id)
        );
    }

    #[test]
    fn inline_tool_batch_completion_is_unchanged() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);

        let completed = drive
            .resume_tool_batch_outcome(
                ToolBatchOutcome::completed(completed_tool_result(&request)),
                90,
            )
            .expect("complete inline batch");
        let entries = commit_action(&mut drive, completed);
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::Tool(ToolEvent::CallCompleted { .. })
        ));

        let active_run = drive.state().runs.active.as_ref().expect("active run");
        let batch = active_run
            .tool_batches
            .get(&request.batch_id)
            .expect("active tool batch");
        assert!(active_run.parked_tool_batch.is_none());
        assert_eq!(batch.calls[0].status, ToolCallStatus::Succeeded);

        let completed = drive.next_action(91, 64).expect("complete batch");
        let entries = commit_action(&mut drive, completed);
        assert!(entries.iter().all(|entry| {
            !matches!(
                entry.event,
                CoreAgentEvent::Tool(
                    ToolEvent::BatchParked { .. } | ToolEvent::BatchUnparked { .. }
                )
            )
        }));
        assert!(entries.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Tool(ToolEvent::BatchCompleted { .. })
        )));
    }

    #[test]
    fn tool_batch_result_materializes_extra_model_visible_entries() {
        let session_id = SessionId::new("session-extra-tool-context");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let tool_result_ref = BlobRef::from_bytes(b"wait completed");
        let extra_ref = BlobRef::from_bytes(b"extra visible message");
        let mut result = completed_tool_result(&request);
        result.results[0]
            .model_visible_context_entries
            .push(message_input(ContextMessageRole::User, extra_ref.clone()));

        let completed = drive
            .resume_tool_batch_outcome(ToolBatchOutcome::completed(result), 90)
            .expect("complete inline batch");
        commit_action(&mut drive, completed);
        for observed_at_ms in 91..100 {
            if drive.state().context.entries.iter().any(|entry| {
                matches!(
                    entry.kind,
                    ContextEntryKind::Message {
                        role: ContextMessageRole::User
                    }
                ) && entry.content.content_ref == extra_ref
            }) {
                break;
            }
            let action = drive
                .next_action(observed_at_ms, 64)
                .expect("materialize result context");
            commit_action(&mut drive, action);
        }

        assert!(drive.state().context.entries.iter().any(|entry| {
            matches!(entry.kind, ContextEntryKind::ToolResult { .. })
                && entry.content.content_ref == tool_result_ref
        }));
        assert!(drive.state().context.entries.iter().any(|entry| {
            matches!(
                entry.kind,
                ContextEntryKind::Message {
                    role: ContextMessageRole::User
                }
            ) && entry.content.content_ref == extra_ref
        }));
    }

    fn request_run_with_submission(
        drive: &mut CoreAgentDrive,
        submission_id: &str,
        input_ref: BlobRef,
    ) -> Result<CoreAgentAction, CoreAgentDriveError> {
        drive.admit_command(
            request_run_command(
                Some(crate::SubmissionId::new(submission_id)),
                user_input(input_ref),
                run_config(),
            ),
            20,
        )
    }

    #[test]
    fn a_digest_as_a_submission_id_and_as_a_whole_reply_reaches_the_log_and_roots_nothing() {
        let digest = BlobRef::from_bytes(b"an image, never stored here").to_string();
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);
        let mut stored = Vec::new();
        let mut commit = |drive: &mut CoreAgentDrive, action: CoreAgentAction| {
            if let CoreAgentAction::AppendEvents { events, .. } = &action {
                stored.extend(events.iter().map(|event| event.event.clone()));
            }
            commit_action(drive, action);
        };
        let accepted =
            request_run_with_submission(&mut drive, &digest, BlobRef::from_bytes(b"x")).unwrap();
        commit(&mut drive, accepted);
        let request = loop {
            match drive.next_action_unbounded(30).unwrap() {
                CoreAgentAction::GenerateLlm { request } => break request,
                action => commit(&mut drive, action),
            }
        };
        let reply = BlobRef::from_bytes(b"the stored reply");
        let mut entry = message_input(ContextMessageRole::Assistant, reply.clone());
        entry.preview = Some(digest.clone());
        let action = drive
            .resume_generation(
                generation_result(
                    &request,
                    LlmGenerationStatus::Succeeded,
                    LlmFinish::Stop,
                    vec![entry],
                    Vec::new(),
                ),
                40,
            )
            .unwrap();
        commit(&mut drive, action);
        while let action @ CoreAgentAction::AppendEvents { .. } =
            drive.next_action_unbounded(50).unwrap()
        {
            commit(&mut drive, action);
        }
        assert_eq!(drive.state().runs.finished.len(), 1);

        let digest = BlobRef::parse(digest).unwrap();
        let mut scanned = BTreeSet::new();
        let mut roots = BTreeSet::new();
        for event in &stored {
            scanned.extend(crate::storage::collect_blob_refs(&event.payload));
            roots.extend(crate::storage::event_blob_roots(event).unwrap());
        }
        assert!(scanned.contains(&digest), "the digest is in the log");
        assert!(!roots.contains(&digest), "and holds no blob");
        assert!(roots.contains(&reply));
    }

    #[test]
    fn duplicate_submission_admits_as_no_op_while_queued() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);

        let accepted =
            request_run_with_submission(&mut drive, "retry_1", BlobRef::from_bytes(b"x"))
                .expect("first request run");
        commit_action(&mut drive, accepted);
        assert_eq!(drive.state().runs.queued.len(), 1);

        let duplicate =
            request_run_with_submission(&mut drive, "retry_1", BlobRef::from_bytes(b"x"))
                .expect("duplicate request run");
        assert!(
            !matches!(duplicate, CoreAgentAction::AppendEvents { .. }),
            "duplicate submission must not append events: {duplicate:?}"
        );
        assert_eq!(drive.state().runs.queued.len(), 1);
    }

    #[test]
    fn duplicate_submission_with_different_input_is_rejected() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);

        let accepted =
            request_run_with_submission(&mut drive, "retry_1", BlobRef::from_bytes(b"x"))
                .expect("first request run");
        commit_action(&mut drive, accepted);

        let error =
            request_run_with_submission(&mut drive, "retry_1", BlobRef::from_bytes(b"other"))
                .expect_err("duplicate with different input must fail");
        let CoreAgentDriveError::Command(CommandError::Rejected(rejection)) = error else {
            panic!("expected command rejection, got: {error:?}");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::DuplicateSubmission);
    }

    #[test]
    fn duplicate_submission_with_different_terminal_notification_is_rejected() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);
        let command = |token: &str| {
            let mut command = request_run_command(
                Some(crate::SubmissionId::new("retry_notify")),
                user_input(BlobRef::from_bytes(b"x")),
                run_config(),
            );
            let CoreAgentCommand::RequestRun(request) = &mut command else {
                unreachable!("request_run_command always constructs RequestRun");
            };
            request.notify_on_terminal = vec![crate::RunTerminalNotifyIntent {
                holder_workflow_id: "controller-1".to_owned(),
                token: token.to_owned(),
            }];
            command
        };

        let accepted = drive
            .admit_command(command("token-1"), 20)
            .expect("first request run");
        commit_action(&mut drive, accepted);
        let duplicate = drive
            .admit_command(command("token-1"), 21)
            .expect("identical notification retry");
        assert!(!matches!(duplicate, CoreAgentAction::AppendEvents { .. }));

        let error = drive
            .admit_command(command("token-2"), 22)
            .expect_err("different terminal token must fail");
        let CoreAgentDriveError::Command(CommandError::Rejected(rejection)) = error else {
            panic!("expected command rejection, got: {error:?}");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::DuplicateSubmission);
    }

    #[test]
    fn duplicate_submission_after_run_completion_admits_as_no_op() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-a"), CoreAgentState::new());
        open_session(&mut drive);

        let accepted =
            request_run_with_submission(&mut drive, "retry_1", BlobRef::from_bytes(b"x"))
                .expect("first request run");
        commit_action(&mut drive, accepted);
        let llm_request = drive_until_generate(&mut drive);
        let resumed = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: llm_request.run_id,
                    turn_id: llm_request.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: None,
                    rejected_entry_ids: Vec::new(),
                    context_entries: Vec::new(),
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: Some("resp-1".to_owned()),
                        finish: LlmFinish::Stop,
                        usage: None,
                        tool_calls: Vec::new(),
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                30,
            )
            .expect("resume generation");
        commit_action(&mut drive, resumed);
        let complete_run = drive.next_action(31, 64).expect("complete run");
        commit_action(&mut drive, complete_run);
        let completed = drive.state().runs.finished.last().expect("completed run");
        assert_eq!(completed.status, RunStatus::Completed);

        let duplicate =
            request_run_with_submission(&mut drive, "retry_1", BlobRef::from_bytes(b"x"))
                .expect("duplicate after completion");
        assert!(
            !matches!(duplicate, CoreAgentAction::AppendEvents { .. }),
            "duplicate submission must not append events: {duplicate:?}"
        );
        assert_eq!(drive.state().runs.finished.len(), 1);
        assert!(drive.state().runs.queued.is_empty());

        let mismatch =
            request_run_with_submission(&mut drive, "retry_1", BlobRef::from_bytes(b"other"))
                .expect_err("completed duplicate with different input must fail");
        let CoreAgentDriveError::Command(CommandError::Rejected(rejection)) = mismatch else {
            panic!("expected command rejection, got: {mismatch:?}");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::DuplicateSubmission);
    }

    fn drain_to_idle(drive: &mut CoreAgentDrive, observed_at_ms: u64) {
        loop {
            let action = drive.next_action(observed_at_ms, 64).expect("next action");
            match action {
                CoreAgentAction::Idle | CoreAgentAction::Closed => return,
                CoreAgentAction::AppendEvents { .. } => {
                    commit_action(drive, action);
                }
                other => panic!("unexpected action while draining: {other:?}"),
            }
        }
    }

    /// Regression for the 2026-07-06 incident: a cancellation that lands
    /// while a tool batch is parked must still reach `cancelled` once the
    /// parked batch unparks. Previously the tooling planner refused to
    /// complete batches for non-`active` runs while the run planner refused
    /// to cancel with an open batch — a planner deadlock.
    #[test]
    fn unpark_of_parked_batch_while_cancelling_reaches_cancelled() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let parked = park_on_wait_promise(&mut drive, &request);
        let parked = drive
            .resume_tool_batch_outcome(parked, 90)
            .expect("park tool batch");
        commit_action(&mut drive, parked);

        let cancel = drive
            .admit_command(
                CoreAgentCommand::CancelRun {
                    requested_by: None,
                    run_id: request.run_id,
                },
                91,
            )
            .expect("request cancellation");
        commit_action(&mut drive, cancel);
        assert_eq!(
            drive
                .state()
                .runs
                .active
                .as_ref()
                .expect("active run")
                .status,
            RunStatus::Cancelling
        );

        let resumed = drive
            .admit_command(
                unpark_tool_batch_command_with_claim(&request, AwaitOutcome::Cancelled),
                92,
            )
            .expect("unpark while cancelling");
        commit_action(&mut drive, resumed);

        // No grace turn: once the resumed batch has drained, the run
        // is cancelled without another model call (`drain_to_idle` panics on
        // any `GenerateLlm` action).
        drain_to_idle(&mut drive, 94);
        assert!(drive.state().runs.active.is_none());
        let completed = drive.state().runs.finished.last().expect("run record");
        assert_eq!(completed.status, RunStatus::Cancelled);
    }

    #[test]
    fn force_cancel_run_reaps_parked_cancelling_run_and_retries_are_noops() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let parked = park_on_wait_promise(&mut drive, &request);
        let parked = drive
            .resume_tool_batch_outcome(parked, 90)
            .expect("park tool batch");
        commit_action(&mut drive, parked);
        let cancel = drive
            .admit_command(
                CoreAgentCommand::CancelRun {
                    requested_by: None,
                    run_id: request.run_id,
                },
                91,
            )
            .expect("request cancellation");
        commit_action(&mut drive, cancel);

        let run_id = drive.state().runs.active.as_ref().expect("active").run_id;
        let forced = drive
            .admit_command(CoreAgentCommand::ForceCancelRun { run_id }, 95)
            .expect("force cancel");
        let entries = commit_action(&mut drive, forced);
        assert!(entries.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Run(crate::RunEvent::ForceCancelled { .. })
        )));
        assert!(drive.state().runs.active.is_none());
        assert_eq!(
            drive.state().runs.finished.last().expect("record").status,
            RunStatus::Cancelled
        );

        let retry = drive
            .admit_command(CoreAgentCommand::ForceCancelRun { run_id }, 96)
            .expect("force cancel retry");
        assert!(
            !matches!(retry, CoreAgentAction::AppendEvents { .. }),
            "force cancel retry must be a no-op: {retry:?}"
        );
    }

    #[test]
    fn force_close_cancels_active_and_queued_work_and_closes() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let parked = park_on_wait_promise(&mut drive, &request);
        let parked = drive
            .resume_tool_batch_outcome(parked, 90)
            .expect("park tool batch");
        commit_action(&mut drive, parked);

        let queued = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"queued input")),
                    run_config(),
                ),
                91,
            )
            .expect("queue second run");
        commit_action(&mut drive, queued);
        assert_eq!(drive.state().runs.queued.len(), 1);

        let close = drive
            .admit_command(CoreAgentCommand::CloseSession { force: true }, 95)
            .expect("force close");
        let entries = commit_action(&mut drive, close);
        // Force-cancelling the parked run cascades to its run-scoped wait
        // promise; the order is force-cancel, queued-cancel, closed.
        let position = |predicate: fn(&CoreAgentEvent) -> bool| {
            entries
                .iter()
                .position(|entry| predicate(&entry.event))
                .expect("event present")
        };
        let force_cancelled = position(|event| {
            matches!(
                event,
                CoreAgentEvent::Run(crate::RunEvent::ForceCancelled { .. })
            )
        });
        let queued_cancelled = position(|event| {
            matches!(
                event,
                CoreAgentEvent::Run(crate::RunEvent::QueuedCancelled { .. })
            )
        });
        let closed = position(|event| {
            matches!(
                event,
                CoreAgentEvent::Lifecycle(crate::CoreAgentLifecycleEvent::Closed)
            )
        });
        assert!(force_cancelled < queued_cancelled && queued_cancelled < closed);
        assert!(entries.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Promise(crate::PromiseEvent::Cancelled { .. })
        )));
        assert_eq!(drive.state().lifecycle.status, CoreAgentStatus::Closed);
        assert!(drive.state().runs.active.is_none());
        assert!(drive.state().runs.queued.is_empty());
        assert_eq!(drive.state().runs.finished.len(), 2);
        assert!(
            drive
                .state()
                .runs
                .finished
                .iter()
                .all(|record| record.status == RunStatus::Cancelled)
        );

        let retry = drive
            .admit_command(CoreAgentCommand::CloseSession { force: true }, 96)
            .expect("force close retry");
        assert!(
            !matches!(retry, CoreAgentAction::AppendEvents { .. }),
            "force close retry must be a no-op: {retry:?}"
        );
    }

    #[test]
    fn close_without_force_still_rejects_active_work() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        drive_to_single_tool_invocation(&mut drive);
        let rejected = drive
            .admit_command(CoreAgentCommand::CloseSession { force: false }, 95)
            .expect_err("close with active work must be rejected");
        let CoreAgentDriveError::Command(CommandError::Rejected(rejection)) = rejected else {
            panic!("expected command rejection, got: {rejected:?}");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::ActiveWork);
    }

    fn promise_tool_result(
        request: &ToolInvocationBatchRequest,
        promise_id: &str,
    ) -> ToolInvocationBatchResult {
        let mut result = completed_tool_result(request);
        result.results[0].effects = vec![crate::promise_create_effect(
            &crate::PromiseId::new(promise_id),
            &crate::PromiseSource::Timer {
                fire_at_ms: u64::MAX,
            },
            None,
        )];
        result
    }

    #[test]
    fn pushed_accepted_workflow_tool_stays_successful_after_delivery_failure() {
        let session_id = SessionId::new("session-tool");
        let universe_id = uuid::Uuid::from_u128(7);
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let definition = WorkflowToolDefinition {
            workflow_tool_id: WorkflowToolId::new("report"),
            schema_revision: 1,
            semantic_type: "lightspeed.work.report.v1".to_owned(),
            tool: test_tool_spec("work_report"),
        };
        let controller = WorkflowEndpointRef {
            workflow_id: "opaque work workflow id".to_owned(),
            workflow_kind: "agent_work".to_owned(),
        };
        let declaration = crate::DeclaredSessionWorkflowTools::v1(
            Some(controller.clone()),
            vec![crate::WorkflowToolDeclaration::new(
                definition.clone(),
                crate::WorkflowToolTarget::Bound {
                    receiver: controller,
                    dispatch: crate::BoundWorkflowToolDispatch::Push,
                },
                crate::WorkflowToolCompletion::Accepted,
            )],
        );
        let open = drive
            .admit_command(
                CoreAgentCommand::OpenDeclaredSession {
                    config: config(),
                    session_universe_id: universe_id,
                    workflow_tools: declaration,
                },
                10,
            )
            .expect("open declared session");
        commit_action(&mut drive, open);
        install_test_tool(&mut drive, "work_report");
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(&mut drive);
        let request = drive_until_tool_batch_request(&mut drive, generation, "work_report");
        let binding = drive
            .state()
            .workflow_tools
            .bindings
            .get(&definition.workflow_tool_id)
            .cloned()
            .expect("durable binding");
        let call = &request.calls[0];
        let invocation_id = crate::WorkflowToolInvocationId::for_call(
            universe_id,
            &session_id,
            request.run_id,
            request.turn_id,
            request.batch_id,
            &call.call_id,
            &binding.binding_fingerprint,
        );
        let invocation = WorkflowToolInvocation {
            invocation_id: invocation_id.clone(),
            workflow_tool_id: definition.workflow_tool_id,
            semantic_type: definition.semantic_type,
            schema_revision: definition.schema_revision,
            binding_fingerprint: binding.binding_fingerprint,
            session_universe_id: universe_id,
            session_id,
            run_id: request.run_id,
            turn_id: request.turn_id,
            tool_batch_id: request.batch_id,
            tool_call_id: call.call_id.clone(),
            arguments_ref: call.arguments_ref.clone(),
            execution_context_ref: None,
            completion_promises: None,
        };
        let mut result = completed_tool_result(&request);
        result.results[0].effects = vec![crate::workflow_tool_invoke_effect(&invocation)];

        let resumed = drive
            .resume_tool_batch(result, 90)
            .expect("resume workflow tool");
        let CoreAgentAction::AppendEvents { events, .. } = &resumed else {
            panic!("expected append");
        };
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event.kind, crate::event_kind::TOOL_CALL_COMPLETED);
        assert_eq!(
            events[1].event.kind,
            crate::event_kind::WORKFLOW_TOOL_INVOKED
        );

        commit_action(&mut drive, resumed);
        assert_eq!(
            drive
                .state()
                .workflow_tools
                .bound_invocations
                .get(&invocation_id),
            Some(&invocation)
        );
        assert!(drive.state().promises.promises.is_empty());

        let failed = drive
            .admit_command(
                CoreAgentCommand::FailWorkflowToolDelivery {
                    invocation_id: invocation_id.clone(),
                    error_ref: BlobRef::from_bytes(b"receiver unreachable"),
                },
                95,
            )
            .expect("record pushed Accepted delivery failure");
        let entries = commit_action(&mut drive, failed);
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::WorkflowTool(crate::WorkflowToolEvent::DeliveryFailed { .. })
        ));
        let active = drive.state().runs.active.as_ref().expect("active run");
        let batch = active
            .tool_batches
            .get(&request.batch_id)
            .expect("active tool batch");
        let call = batch
            .calls
            .iter()
            .find(|state| state.call.call_id == invocation.tool_call_id)
            .expect("workflow tool call");
        assert_eq!(call.status, ToolCallStatus::Succeeded);
        assert!(call.result.as_ref().is_some_and(|result| {
            result.status == ToolCallStatus::Succeeded && result.error_ref.is_none()
        }));
    }

    /// Admit one joined start-on-call invocation under a binding declaring
    /// `binding_deadline`, with `stamped` as the deadline on its trusted effect.
    fn resume_joined_start_call(
        binding_deadline: Option<u64>,
        stamped: Option<u64>,
    ) -> (
        CoreAgentDrive,
        Result<CoreAgentAction, CoreAgentDriveError>,
        crate::PromiseId,
    ) {
        let session_id = SessionId::new("session-tool");
        let universe_id = uuid::Uuid::from_u128(7);
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let definition = WorkflowToolDefinition {
            workflow_tool_id: WorkflowToolId::new("delegate"),
            schema_revision: 1,
            semantic_type: "lightspeed.delegate.v1".to_owned(),
            tool: test_tool_spec("delegate"),
        };
        let declaration = crate::DeclaredSessionWorkflowTools::v1(
            None,
            vec![crate::WorkflowToolDeclaration::new(
                definition.clone(),
                crate::WorkflowToolTarget::Start {
                    start: crate::WorkflowStartRef {
                        recipe_format: 1,
                        recipe_revision: 1,
                        recipe_ref: BlobRef::from_bytes(b"recipe"),
                        recipe_fingerprint: "recipe-fingerprint".to_owned(),
                    },
                },
                crate::WorkflowToolCompletion::Joined {
                    reply_schema_ref: None,
                    deadline_after_ms: binding_deadline,
                },
            )],
        );
        let open = drive
            .admit_command(
                CoreAgentCommand::OpenDeclaredSession {
                    config: config(),
                    session_universe_id: universe_id,
                    workflow_tools: declaration,
                },
                10,
            )
            .expect("open declared session");
        commit_action(&mut drive, open);
        install_test_tool(&mut drive, "delegate");
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(&mut drive);
        let request = drive_until_tool_batch_request(&mut drive, generation, "delegate");
        let binding = drive
            .state()
            .workflow_tools
            .bindings
            .get(&definition.workflow_tool_id)
            .cloned()
            .expect("durable binding");
        let call = &request.calls[0];
        let promise_id = crate::PromiseId::from_number(1);
        let invocation = WorkflowToolInvocation {
            invocation_id: crate::WorkflowToolInvocationId::for_call(
                universe_id,
                &session_id,
                request.run_id,
                request.turn_id,
                request.batch_id,
                &call.call_id,
                &binding.binding_fingerprint,
            ),
            workflow_tool_id: definition.workflow_tool_id,
            semantic_type: definition.semantic_type,
            schema_revision: definition.schema_revision,
            binding_fingerprint: binding.binding_fingerprint,
            session_universe_id: universe_id,
            session_id,
            run_id: request.run_id,
            turn_id: request.turn_id,
            tool_batch_id: request.batch_id,
            tool_call_id: call.call_id.clone(),
            arguments_ref: call.arguments_ref.clone(),
            execution_context_ref: None,
            completion_promises: Some(BTreeMap::from([(
                crate::REPLY_COMPLETION_KEY.to_owned(),
                promise_id.clone(),
            )])),
        };
        let mut result = completed_tool_result(&request);
        result.results[0].effects = vec![crate::with_completion_deadline(
            crate::workflow_tool_invoke_effect(&invocation),
            stamped,
        )];
        let resumed = drive.resume_tool_batch(result, 90);
        (drive, resumed, promise_id)
    }

    #[test]
    fn a_joined_start_call_with_no_deadline_parks_until_something_answers() {
        let (mut drive, resumed, promise_id) = resume_joined_start_call(None, None);
        commit_action(&mut drive, resumed.expect("admit the joined call"));

        let active = drive.state().runs.active.as_ref().expect("active run");
        assert_eq!(active.status, RunStatus::Parked);
        let parked = active.parked_tool_batch.as_ref().expect("parked batch");
        assert_eq!(parked.suspension.spec().deadline_at_ms, None);
        let promise = &drive.state().promises.promises[&promise_id];
        assert_eq!(promise.deadline_at_ms, None);
        let steering = drive
            .admit_command(steer_command(active.run_id), 91)
            .unwrap();
        commit_action(&mut drive, steering);
        assert_eq!(await_wake(drive.state(), u64::MAX), None);
    }

    #[test]
    fn a_joined_call_must_carry_exactly_the_deadline_its_binding_declares() {
        for (binding_deadline, stamped) in [
            (Some(60_000), None),
            (Some(60_000), Some(0)),
            (None, Some(60_090)),
        ] {
            let (_, resumed, _) = resume_joined_start_call(binding_deadline, stamped);
            assert!(
                matches!(
                    resumed,
                    Err(CoreAgentDriveError::Domain(
                        DomainError::InvariantViolation(_)
                    ))
                ),
                "binding {binding_deadline:?} stamped {stamped:?}"
            );
        }
        let (_, resumed, _) = resume_joined_start_call(Some(60_000), Some(60_090));
        resumed.expect("a stamp that matches the binding is admitted");
    }

    #[test]
    fn joined_workflow_tool_parks_and_resumes_the_original_call() {
        let session_id = SessionId::new("session-tool");
        let universe_id = uuid::Uuid::from_u128(7);
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let definition = WorkflowToolDefinition {
            workflow_tool_id: WorkflowToolId::new("send"),
            schema_revision: 1,
            semantic_type: "lightspeed.message.receipt.v1".to_owned(),
            tool: test_tool_spec("message_send"),
        };
        let declaration = crate::DeclaredSessionWorkflowTools::v1(
            None,
            vec![crate::WorkflowToolDeclaration::new(
                definition.clone(),
                crate::WorkflowToolTarget::Bound {
                    receiver: WorkflowEndpointRef {
                        workflow_id: "channels controller".to_owned(),
                        workflow_kind: "channels.session".to_owned(),
                    },
                    dispatch: crate::BoundWorkflowToolDispatch::Push,
                },
                crate::WorkflowToolCompletion::Joined {
                    reply_schema_ref: None,
                    deadline_after_ms: Some(60_000),
                },
            )],
        );
        let open = drive
            .admit_command(
                CoreAgentCommand::OpenDeclaredSession {
                    config: config(),
                    session_universe_id: universe_id,
                    workflow_tools: declaration,
                },
                10,
            )
            .expect("open declared session");
        commit_action(&mut drive, open);
        install_test_tool(&mut drive, "message_send");
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(&mut drive);
        let request = drive_until_tool_batch_request(&mut drive, generation, "message_send");
        let binding = drive
            .state()
            .workflow_tools
            .bindings
            .get(&definition.workflow_tool_id)
            .cloned()
            .expect("durable binding");
        let call = &request.calls[0];
        let invocation_id = crate::WorkflowToolInvocationId::for_call(
            universe_id,
            &session_id,
            request.run_id,
            request.turn_id,
            request.batch_id,
            &call.call_id,
            &binding.binding_fingerprint,
        );
        let promise_id = crate::PromiseId::from_number(1);
        let invocation = WorkflowToolInvocation {
            invocation_id: invocation_id.clone(),
            workflow_tool_id: definition.workflow_tool_id,
            semantic_type: definition.semantic_type,
            schema_revision: definition.schema_revision,
            binding_fingerprint: binding.binding_fingerprint,
            session_universe_id: universe_id,
            session_id,
            run_id: request.run_id,
            turn_id: request.turn_id,
            tool_batch_id: request.batch_id,
            tool_call_id: call.call_id.clone(),
            arguments_ref: call.arguments_ref.clone(),
            execution_context_ref: None,
            completion_promises: Some(BTreeMap::from([(
                crate::REPLY_COMPLETION_KEY.to_owned(),
                promise_id.clone(),
            )])),
        };
        let mut result = completed_tool_result(&request);
        result.results[0].effects = vec![crate::with_completion_deadline(
            crate::workflow_tool_invoke_effect(&invocation),
            Some(60_090),
        )];

        let parked = drive
            .resume_tool_batch(result, 90)
            .expect("admit Joined workflow tool");
        let CoreAgentAction::AppendEvents { events, .. } = &parked else {
            panic!("expected joined admission append");
        };
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].event.kind, crate::event_kind::PROMISE_CREATED);
        assert_eq!(events[1].event.kind, crate::event_kind::TOOL_BATCH_PARKED);
        assert_eq!(
            events[2].event.kind,
            crate::event_kind::WORKFLOW_TOOL_INVOKED
        );
        assert!(
            !events
                .iter()
                .any(|event| { event.event.kind == crate::event_kind::TOOL_CALL_COMPLETED })
        );
        commit_action(&mut drive, parked);

        let active = drive.state().runs.active.as_ref().expect("active run");
        assert_eq!(active.status, RunStatus::Parked);
        let suspension = active.parked_tool_batch.as_ref().expect("parked batch");
        assert!(matches!(
            &suspension.suspension,
            ToolBatchSuspension::JoinedWorkflowCalls { calls, spec }
                if calls.len() == 1
                    && calls[0].call_id == call.call_id
                    && calls[0].invocation_id == invocation_id
                    && calls[0].promise_id == promise_id
                    && spec.promise_ids == vec![promise_id.clone()]
        ));
        let promise = drive
            .state()
            .promises
            .promises
            .get(&promise_id)
            .expect("internal reply Promise");
        assert_eq!(promise.ownership, PromiseOwnership::Runtime);
        assert_eq!(promise.deadline_at_ms, Some(60_090));
        assert!(
            validate_await_spec_for_active_run(
                drive.state(),
                request.run_id,
                &AwaitSpec {
                    promise_ids: vec![promise_id.clone()],
                    mode: AwaitMode::All,
                    deadline_at_ms: None,
                }
            )
            .is_err()
        );
        for effect in [
            crate::promise_cancel_effect(&promise_id),
            crate::promise_detach_effect(&promise_id),
        ] {
            let forbidden = ToolInvocationBatchResult {
                run_id: request.run_id,
                turn_id: request.turn_id,
                batch_id: request.batch_id,
                results: vec![ToolInvocationResult {
                    attachments: Vec::new(),
                    duration_ms: None,
                    output_bytes: None,
                    truncated: false,
                    call_id: call.call_id.clone(),
                    status: ToolCallStatus::Succeeded,
                    output_ref: None,
                    model_visible_context_entries: Vec::new(),
                    error_ref: None,
                    effects: vec![effect],
                }],
            };
            let error =
                tool_call_completed_proposals(drive.state(), Some(drive.session_id()), forbidden)
                    .expect_err("runtime-owned Promise rejects model control");
            assert!(error.to_string().contains("runtime-owned"));
        }
        for (promise_status, expected_call_status) in [
            (PromiseStatus::Failed, ToolCallStatus::Failed),
            (PromiseStatus::Cancelled, ToolCallStatus::Cancelled),
        ] {
            let mut terminal_state = drive.state().clone();
            let promise = terminal_state
                .promises
                .promises
                .get_mut(&promise_id)
                .expect("internal reply Promise");
            promise.status = promise_status;
            promise.error_ref = (promise_status == PromiseStatus::Failed)
                .then(|| BlobRef::from_bytes(b"reply failed"));
            let resumed = joined_workflow_unpark_result(&terminal_state, false, &[])
                .expect("map terminal Joined Promise");
            assert_eq!(resumed.results[0].call_id, call.call_id);
            assert_eq!(resumed.results[0].status, expected_call_status);
        }
        let mut cancelling_state = drive.state().clone();
        cancelling_state
            .runs
            .active
            .as_mut()
            .expect("active run")
            .status = RunStatus::Cancelling;
        let cancellation = unpark_tool_batch_proposals(
            &cancelling_state,
            UnparkToolBatchCommand {
                run_id: request.run_id,
                batch_id: request.batch_id,
                claim: AwaitOutcome::Cancelled,
                claim_observed_at_ms: 100,
                output: ToolBatchUnparkOutput::JoinedWorkflowCalls {
                    additional_context: Vec::new(),
                },
            },
        )
        .expect("cancel parked Joined batch");
        assert!(matches!(
            cancellation[0].event,
            CoreAgentEvent::Promise(PromiseEvent::Cancelled { .. })
        ));
        assert!(cancellation.iter().any(|proposal| matches!(
            &proposal.event,
            CoreAgentEvent::Tool(ToolEvent::CallCompleted { result, .. })
                if result.status == ToolCallStatus::Cancelled
        )));

        let payload_ref = BlobRef::from_bytes(br#"{"receipt":"sent"}"#);
        let resolved = drive
            .admit_command(
                CoreAgentCommand::ResolvePromise {
                    promise_id: promise_id.clone(),
                    resolution: crate::PromiseResolution::Resolved {
                        payload_ref: Some(payload_ref.clone()),
                    },
                },
                100,
            )
            .expect("resolve Joined reply");
        commit_action(&mut drive, resolved);
        assert_eq!(await_wake(drive.state(), 100), Some(AwaitOutcome::Terminal));

        // The payload named one image; it follows the result as a media entry.
        let handed_over = crate::media::MediaDescriptor::new(
            BlobRef::from_bytes(b"png bytes"),
            "image/png",
            Some("render.png"),
        )
        .expect("admitted descriptor");
        let metadata = crate::Attachment::File(crate::FileAttachment::new(
            BlobRef::from_bytes(b"asset"),
            "asset.txt".into(),
            None,
        ));
        let mut replayed =
            CoreAgentDrive::from_replayed(drive.session_id().clone(), drive.state().clone());
        let resumed = drive
            .admit_command(
                CoreAgentCommand::UnparkToolBatch(UnparkToolBatchCommand {
                    run_id: request.run_id,
                    batch_id: request.batch_id,
                    claim: AwaitOutcome::Terminal,
                    claim_observed_at_ms: 100,
                    output: ToolBatchUnparkOutput::JoinedWorkflowCalls {
                        additional_context: vec![crate::PromiseContextEntries {
                            attachments: vec![metadata.clone()],
                            promise_id: promise_id.clone(),
                            entries: vec![handed_over.context_entry()],
                        }],
                    },
                }),
                100,
            )
            .expect("unpark Joined batch");
        let entries = commit_action(&mut drive, resumed);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::Tool(ToolEvent::BatchUnparked { .. })
        ));
        let CoreAgentEvent::Tool(ToolEvent::CallCompleted { result, .. }) = &entries[1].event
        else {
            panic!("expected original call completion");
        };
        assert_eq!(result.attachments, vec![metadata]);
        assert_eq!(result.call_id, call.call_id);
        assert_eq!(result.status, ToolCallStatus::Succeeded);
        assert_eq!(result.output_ref.as_ref(), Some(&payload_ref));
        assert_eq!(result.model_visible_context_entries.len(), 2);
        let media_entry = &result.model_visible_context_entries[1];
        assert!(matches!(
            media_entry.kind,
            ContextEntryKind::Message {
                role: ContextMessageRole::User
            }
        ));
        assert_eq!(media_entry.content, handed_over.context_entry().content);
        assert_eq!(media_entry.preview.as_deref(), Some("[image: render.png]"));
        assert!(
            drive
                .state()
                .runs
                .active
                .as_ref()
                .is_some_and(|run| run.parked_tool_batch.is_none())
        );
        replayed
            .resume_appended(
                entries
                    .iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .unwrap();
        assert_eq!(replayed.state(), drive.state());
    }

    #[test]
    fn multiple_joined_calls_park_all_of_and_preserve_completed_ordinary_calls() {
        let session_id = SessionId::new("session-tool");
        let universe_id = uuid::Uuid::from_u128(8);
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let workflow_spec = test_tool_spec("message_send");
        let ordinary_spec = test_tool_spec("local_echo");
        let definition = WorkflowToolDefinition {
            workflow_tool_id: WorkflowToolId::new("send"),
            schema_revision: 1,
            semantic_type: "lightspeed.message.receipt.v1".to_owned(),
            tool: workflow_spec.clone(),
        };
        let open = drive
            .admit_command(
                CoreAgentCommand::OpenDeclaredSession {
                    config: config(),
                    session_universe_id: universe_id,
                    workflow_tools: crate::DeclaredSessionWorkflowTools::v1(
                        None,
                        vec![crate::WorkflowToolDeclaration::new(
                            definition.clone(),
                            crate::WorkflowToolTarget::Bound {
                                receiver: WorkflowEndpointRef {
                                    workflow_id: "channels controller".to_owned(),
                                    workflow_kind: "channels.session".to_owned(),
                                },
                                dispatch: crate::BoundWorkflowToolDispatch::Push,
                            },
                            crate::WorkflowToolCompletion::Joined {
                                reply_schema_ref: None,
                                deadline_after_ms: Some(60_000),
                            },
                        )],
                    ),
                },
                10,
            )
            .expect("open declared session");
        commit_action(&mut drive, open);
        let tools = BTreeMap::from([
            (workflow_spec.id.clone(), workflow_spec),
            (ordinary_spec.id.clone(), ordinary_spec),
        ]);
        let installed = drive
            .admit_command(
                CoreAgentCommand::ReplaceTools {
                    expected_revision: Some(drive.state().tooling.revision),
                    tools,
                },
                15,
            )
            .expect("install mixed toolset");
        commit_action(&mut drive, installed);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(&mut drive);
        let observed_calls = vec![
            ObservedToolCall {
                call_id: ToolCallId::new("call-send-1"),
                target: Some(ToolId::new("message_send").into()),
                tool_name: ToolName::new("message_send"),
                provider_kind: None,
                arguments_ref: BlobRef::from_bytes(br#"{"text":"one"}"#),
                native_call_ref: None,
            },
            ObservedToolCall {
                call_id: ToolCallId::new("call-echo"),
                target: Some(ToolId::new("local_echo").into()),
                tool_name: ToolName::new("local_echo"),
                provider_kind: None,
                arguments_ref: BlobRef::from_bytes(br#"{"text":"echo"}"#),
                native_call_ref: None,
            },
            ObservedToolCall {
                call_id: ToolCallId::new("call-send-2"),
                target: Some(ToolId::new("message_send").into()),
                tool_name: ToolName::new("message_send"),
                provider_kind: None,
                arguments_ref: BlobRef::from_bytes(br#"{"text":"two"}"#),
                native_call_ref: None,
            },
        ];
        let request =
            drive_until_tool_batch_request_with_calls(&mut drive, generation, observed_calls);
        let binding = drive
            .state()
            .workflow_tools
            .bindings
            .get(&definition.workflow_tool_id)
            .cloned()
            .expect("binding");
        let promise_ids = crate::PromiseIdAllocator::new(request.promise_id_base);
        let mut joined_ids = Vec::new();
        let mut results = Vec::new();
        for call in &request.calls {
            if call.tool_name.as_str() == "local_echo" {
                let content_ref = BlobRef::from_bytes(b"echo complete");
                results.push(ToolInvocationResult {
                    attachments: Vec::new(),
                    duration_ms: None,
                    output_bytes: None,
                    truncated: false,
                    call_id: call.call_id.clone(),
                    status: ToolCallStatus::Succeeded,
                    output_ref: Some(content_ref.clone()),
                    model_visible_context_entries: vec![
                        ToolInvocationResult::tool_result_context_entry(
                            &call.call_id,
                            ToolCallStatus::Succeeded,
                            content_ref,
                        ),
                    ],
                    error_ref: None,
                    effects: Vec::new(),
                });
                continue;
            }
            let invocation_id = crate::WorkflowToolInvocationId::for_call(
                universe_id,
                &session_id,
                request.run_id,
                request.turn_id,
                request.batch_id,
                &call.call_id,
                &binding.binding_fingerprint,
            );
            let promise_id = promise_ids.allocate();
            let invocation = WorkflowToolInvocation {
                invocation_id: invocation_id.clone(),
                workflow_tool_id: definition.workflow_tool_id.clone(),
                semantic_type: definition.semantic_type.clone(),
                schema_revision: definition.schema_revision,
                binding_fingerprint: binding.binding_fingerprint.clone(),
                session_universe_id: universe_id,
                session_id: session_id.clone(),
                run_id: request.run_id,
                turn_id: request.turn_id,
                tool_batch_id: request.batch_id,
                tool_call_id: call.call_id.clone(),
                arguments_ref: call.arguments_ref.clone(),
                execution_context_ref: None,
                completion_promises: Some(BTreeMap::from([(
                    crate::REPLY_COMPLETION_KEY.to_owned(),
                    promise_id.clone(),
                )])),
            };
            joined_ids.push((call.call_id.clone(), promise_id));
            results.push(ToolInvocationResult {
                attachments: Vec::new(),
                duration_ms: None,
                output_bytes: None,
                truncated: false,
                call_id: call.call_id.clone(),
                status: ToolCallStatus::Succeeded,
                output_ref: None,
                model_visible_context_entries: Vec::new(),
                error_ref: None,
                effects: vec![crate::with_completion_deadline(
                    crate::workflow_tool_invoke_effect(&invocation),
                    Some(60_090),
                )],
            });
        }
        let parked = drive
            .resume_tool_batch(
                ToolInvocationBatchResult {
                    run_id: request.run_id,
                    turn_id: request.turn_id,
                    batch_id: request.batch_id,
                    results,
                },
                90,
            )
            .expect("park mixed batch");
        commit_action(&mut drive, parked);

        let active = drive.state().runs.active.as_ref().expect("active run");
        let batch = active
            .tool_batches
            .get(&request.batch_id)
            .expect("active batch");
        let echo = batch
            .calls
            .iter()
            .find(|call| call.call.call_id.as_str() == "call-echo")
            .expect("ordinary call");
        assert_eq!(echo.status, ToolCallStatus::Succeeded);
        let ToolBatchSuspension::JoinedWorkflowCalls { calls, spec } = &active
            .parked_tool_batch
            .as_ref()
            .expect("parked batch")
            .suspension
        else {
            panic!("expected joined suspension");
        };
        assert_eq!(calls.len(), 2);
        assert_eq!(spec.mode, AwaitMode::All);
        assert_eq!(spec.promise_ids.len(), 2);

        for (_, promise_id) in &joined_ids {
            let resolved = drive
                .admit_command(
                    CoreAgentCommand::ResolvePromise {
                        promise_id: promise_id.clone(),
                        resolution: crate::PromiseResolution::Resolved {
                            payload_ref: Some(BlobRef::from_bytes(promise_id.as_str().as_bytes())),
                        },
                    },
                    100,
                )
                .expect("resolve Joined reply");
            commit_action(&mut drive, resolved);
        }
        let resumed = drive
            .admit_command(
                CoreAgentCommand::UnparkToolBatch(UnparkToolBatchCommand {
                    run_id: request.run_id,
                    batch_id: request.batch_id,
                    claim: AwaitOutcome::Terminal,
                    claim_observed_at_ms: 100,
                    output: ToolBatchUnparkOutput::JoinedWorkflowCalls {
                        additional_context: Vec::new(),
                    },
                }),
                100,
            )
            .expect("unpark all Joined calls");
        let resumed_entries = commit_action(&mut drive, resumed);
        let completed_call_ids = resumed_entries
            .iter()
            .filter_map(|entry| match &entry.event {
                CoreAgentEvent::Tool(ToolEvent::CallCompleted { result, .. }) => {
                    Some(result.call_id.clone())
                }
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            completed_call_ids,
            joined_ids.into_iter().map(|(call_id, _)| call_id).collect()
        );
    }

    #[test]
    fn explicit_await_and_joined_calls_in_one_batch_fail_without_parking() {
        let session_id = SessionId::new("session-tool");
        let universe_id = uuid::Uuid::from_u128(9);
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        open_session(&mut drive);
        let workflow_spec = test_tool_spec("message_send");
        let definition = WorkflowToolDefinition {
            workflow_tool_id: WorkflowToolId::new("send"),
            schema_revision: 1,
            semantic_type: "lightspeed.message.receipt.v1".to_owned(),
            tool: workflow_spec.clone(),
        };
        let admitted = drive
            .admit_command(
                CoreAgentCommand::AdmitSystemWorkflowTool {
                    session_universe_id: universe_id,
                    declaration: crate::WorkflowToolDeclaration::new(
                        definition.clone(),
                        crate::WorkflowToolTarget::Bound {
                            receiver: WorkflowEndpointRef {
                                workflow_id: "channels controller".to_owned(),
                                workflow_kind: "channels.session".to_owned(),
                            },
                            dispatch: crate::BoundWorkflowToolDispatch::Push,
                        },
                        crate::WorkflowToolCompletion::Joined {
                            reply_schema_ref: None,
                            deadline_after_ms: Some(60_000),
                        },
                    ),
                },
                12,
            )
            .expect("admit Joined system tool");
        commit_action(&mut drive, admitted);
        let await_spec = test_tool_spec(AWAIT_TOOL_ID);
        let installed = drive
            .admit_command(
                CoreAgentCommand::ReplaceTools {
                    expected_revision: Some(drive.state().tooling.revision),
                    tools: BTreeMap::from([
                        (workflow_spec.id.clone(), workflow_spec),
                        (await_spec.id.clone(), await_spec),
                    ]),
                },
                15,
            )
            .expect("install workflow and await tools");
        commit_action(&mut drive, installed);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(&mut drive);
        let request = drive_until_tool_batch_request_with_calls(
            &mut drive,
            generation,
            vec![
                ObservedToolCall {
                    call_id: ToolCallId::new("call-send"),
                    target: Some(ToolId::new("message_send").into()),
                    tool_name: ToolName::new("message_send"),
                    provider_kind: None,
                    arguments_ref: BlobRef::from_bytes(br#"{"text":"one"}"#),
                    native_call_ref: None,
                },
                ObservedToolCall {
                    call_id: ToolCallId::new("call-await"),
                    target: Some(ToolId::new(AWAIT_TOOL_ID).into()),
                    tool_name: ToolName::new("await"),
                    provider_kind: None,
                    arguments_ref: BlobRef::from_bytes(br#"{"promises":["other"]}"#),
                    native_call_ref: None,
                },
            ],
        );
        let binding = drive
            .state()
            .workflow_tools
            .bindings
            .get(&definition.workflow_tool_id)
            .cloned()
            .expect("binding");
        let workflow_call = request
            .calls
            .iter()
            .find(|call| call.tool_name.as_str() == "message_send")
            .expect("workflow call");
        let await_call = request
            .calls
            .iter()
            .find(|call| {
                call.tool_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == AWAIT_TOOL_ID)
            })
            .expect("await call");
        let invocation_id = crate::WorkflowToolInvocationId::for_call(
            universe_id,
            &session_id,
            request.run_id,
            request.turn_id,
            request.batch_id,
            &workflow_call.call_id,
            &binding.binding_fingerprint,
        );
        let promise_id = crate::PromiseId::from_number(1);
        let invocation = WorkflowToolInvocation {
            invocation_id,
            workflow_tool_id: definition.workflow_tool_id,
            semantic_type: definition.semantic_type,
            schema_revision: definition.schema_revision,
            binding_fingerprint: binding.binding_fingerprint,
            session_universe_id: universe_id,
            session_id,
            run_id: request.run_id,
            turn_id: request.turn_id,
            tool_batch_id: request.batch_id,
            tool_call_id: workflow_call.call_id.clone(),
            arguments_ref: workflow_call.arguments_ref.clone(),
            execution_context_ref: None,
            completion_promises: Some(BTreeMap::from([(
                crate::REPLY_COMPLETION_KEY.to_owned(),
                promise_id,
            )])),
        };
        let completed_results = vec![ToolInvocationResult {
            attachments: Vec::new(),
            duration_ms: None,
            output_bytes: None,
            truncated: false,
            call_id: workflow_call.call_id.clone(),
            status: ToolCallStatus::Succeeded,
            output_ref: None,
            model_visible_context_entries: Vec::new(),
            error_ref: None,
            effects: vec![crate::with_completion_deadline(
                crate::workflow_tool_invoke_effect(&invocation),
                Some(60_090),
            )],
        }];
        let rejected = drive
            .park_tool_batch(
                request.batch_id,
                await_call.call_id.clone(),
                completed_results,
                AwaitSpec {
                    promise_ids: Vec::new(),
                    mode: AwaitMode::All,
                    deadline_at_ms: Some(1_000),
                },
                90,
            )
            .expect("deterministically fail incompatible suspension calls");
        let entries = commit_action(&mut drive, rejected);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| matches!(
            &entry.event,
            CoreAgentEvent::Tool(ToolEvent::CallCompleted { result, .. })
                if result.status == ToolCallStatus::Failed
        )));
        assert!(drive.state().workflow_tools.bound_invocations.is_empty());
        assert!(drive.state().promises.promises.is_empty());
        assert!(
            drive
                .state()
                .runs
                .active
                .as_ref()
                .is_some_and(|run| run.parked_tool_batch.is_none())
        );
    }

    #[test]
    fn promise_bearing_workflow_tool_creates_keyed_promises_atomically() {
        let session_id = SessionId::new("session-tool");
        let universe_id = uuid::Uuid::from_u128(7);
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let definition = WorkflowToolDefinition {
            workflow_tool_id: WorkflowToolId::new("approve"),
            schema_revision: 1,
            semantic_type: "lightspeed.approval.request.v1".to_owned(),
            tool: test_tool_spec("request_approval"),
        };
        let controller = WorkflowEndpointRef {
            workflow_id: "opaque work workflow id".to_owned(),
            workflow_kind: "agent_work".to_owned(),
        };
        let receiver = WorkflowEndpointRef {
            workflow_id: "approval plugin workflow id".to_owned(),
            workflow_kind: "approvals".to_owned(),
        };
        let declaration = crate::DeclaredSessionWorkflowTools::v1(
            Some(controller),
            vec![crate::WorkflowToolDeclaration::new(
                definition.clone(),
                crate::WorkflowToolTarget::Bound {
                    receiver: receiver.clone(),
                    dispatch: crate::BoundWorkflowToolDispatch::Push,
                },
                crate::WorkflowToolCompletion::Promises {
                    reply_schema_ref: None,
                    deadline_after_ms: Some(60_000),
                    max_promises: 1,
                    key_source: crate::WorkflowToolCompletionKeySource::Reply,
                },
            )],
        );
        let open = drive
            .admit_command(
                CoreAgentCommand::OpenDeclaredSession {
                    config: config(),
                    session_universe_id: universe_id,
                    workflow_tools: declaration,
                },
                10,
            )
            .expect("open declared session");
        commit_action(&mut drive, open);
        install_test_tool(&mut drive, "request_approval");
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(&mut drive);
        let request = drive_until_tool_batch_request(&mut drive, generation, "request_approval");
        let binding = drive
            .state()
            .workflow_tools
            .bindings
            .get(&definition.workflow_tool_id)
            .cloned()
            .expect("durable binding");
        let call = &request.calls[0];
        let invocation_id = crate::WorkflowToolInvocationId::for_call(
            universe_id,
            &session_id,
            request.run_id,
            request.turn_id,
            request.batch_id,
            &call.call_id,
            &binding.binding_fingerprint,
        );
        let promise_id = crate::PromiseId::from_number(1);
        let invocation = WorkflowToolInvocation {
            invocation_id: invocation_id.clone(),
            workflow_tool_id: definition.workflow_tool_id,
            semantic_type: definition.semantic_type,
            schema_revision: definition.schema_revision,
            binding_fingerprint: binding.binding_fingerprint,
            session_universe_id: universe_id,
            session_id,
            run_id: request.run_id,
            turn_id: request.turn_id,
            tool_batch_id: request.batch_id,
            tool_call_id: call.call_id.clone(),
            arguments_ref: call.arguments_ref.clone(),
            execution_context_ref: None,
            completion_promises: Some(std::collections::BTreeMap::from([(
                crate::REPLY_COMPLETION_KEY.to_owned(),
                promise_id.clone(),
            )])),
        };
        let mut result = completed_tool_result(&request);
        result.results[0].effects = vec![crate::with_completion_deadline(
            crate::workflow_tool_invoke_effect(&invocation),
            Some(90_060_000),
        )];

        let resumed = drive
            .resume_tool_batch(result, 90)
            .expect("resume promise-bearing workflow tool");
        let CoreAgentAction::AppendEvents { events, .. } = &resumed else {
            panic!("expected append");
        };
        // One append: tool completion, keyed promise, then the invoked fact
        // whose apply verifies the promise exists with the canonical source.
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].event.kind, crate::event_kind::TOOL_CALL_COMPLETED);
        assert_eq!(events[1].event.kind, crate::event_kind::PROMISE_CREATED);
        assert_eq!(
            events[2].event.kind,
            crate::event_kind::WORKFLOW_TOOL_INVOKED
        );
        commit_action(&mut drive, resumed);

        let promise = drive
            .state()
            .promises
            .promises
            .get(&promise_id)
            .expect("keyed completion promise");
        assert_eq!(promise.status, crate::PromiseStatus::Pending);
        assert_eq!(
            promise.scope,
            crate::PromiseScope::Run {
                run_id: request.run_id
            }
        );
        assert_eq!(promise.deadline_at_ms, Some(90_060_000));
        assert_eq!(
            promise.source,
            crate::PromiseSource::Workflow {
                producer_workflow_id: receiver.workflow_id.clone(),
                producer_workflow_kind: receiver.workflow_kind.clone(),
                invocation_id: invocation_id.as_str().to_owned(),
                completion_key: crate::REPLY_COMPLETION_KEY.to_owned(),
            }
        );

        // Terminal delivery failure fails the still-pending keyed promise
        // atomically with the DeliveryFailed fact.
        let error_ref = BlobRef::from_bytes(b"receiver unreachable");
        let failed = drive
            .admit_command(
                CoreAgentCommand::FailWorkflowToolDelivery {
                    invocation_id: invocation_id.clone(),
                    error_ref: error_ref.clone(),
                },
                95,
            )
            .expect("terminal delivery failure");
        let entries = commit_action(&mut drive, failed);
        assert_eq!(entries.len(), 2);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::WorkflowTool(crate::WorkflowToolEvent::DeliveryFailed { .. })
        ));
        assert!(matches!(
            entries[1].event,
            CoreAgentEvent::Promise(crate::PromiseEvent::Failed { .. })
        ));
        let promise = drive
            .state()
            .promises
            .promises
            .get(&promise_id)
            .expect("failed promise");
        assert_eq!(promise.status, crate::PromiseStatus::Failed);
        assert_eq!(promise.error_ref, Some(error_ref.clone()));

        // Retried admission with the same error is an idempotent no-op.
        let retry = drive
            .admit_command(
                CoreAgentCommand::FailWorkflowToolDelivery {
                    invocation_id,
                    error_ref,
                },
                96,
            )
            .expect("idempotent retry");
        assert!(
            !matches!(retry, CoreAgentAction::AppendEvents { .. }),
            "delivery-failure retry must be a no-op: {retry:?}"
        );
    }

    #[test]
    fn start_on_call_tool_records_intent_and_keyed_promises_atomically() {
        let session_id = SessionId::new("session-tool");
        let universe_id = uuid::Uuid::from_u128(7);
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let definition = WorkflowToolDefinition {
            workflow_tool_id: WorkflowToolId::new("launch"),
            schema_revision: 1,
            semantic_type: "lightspeed.job.launch.v1".to_owned(),
            tool: test_tool_spec("launch_job"),
        };
        let start = crate::WorkflowStartRef {
            recipe_format: 1,
            recipe_revision: 1,
            recipe_ref: BlobRef::from_bytes(b"{\"workflowType\":\"t\",\"taskQueue\":\"q\"}"),
            recipe_fingerprint: "wtr:sha256:recipe".to_owned(),
        };
        let declaration = crate::DeclaredSessionWorkflowTools::v1(
            None,
            vec![crate::WorkflowToolDeclaration::new(
                definition.clone(),
                crate::WorkflowToolTarget::Start {
                    start: start.clone(),
                },
                crate::WorkflowToolCompletion::Promises {
                    reply_schema_ref: None,
                    deadline_after_ms: None,
                    max_promises: 1,
                    key_source: crate::WorkflowToolCompletionKeySource::Reply,
                },
            )],
        );
        let open = drive
            .admit_command(
                CoreAgentCommand::OpenDeclaredSession {
                    config: config(),
                    session_universe_id: universe_id,
                    workflow_tools: declaration,
                },
                10,
            )
            .expect("open declared session");
        commit_action(&mut drive, open);
        install_test_tool(&mut drive, "launch_job");
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(&mut drive);
        let request = drive_until_tool_batch_request(&mut drive, generation, "launch_job");
        let binding = drive
            .state()
            .workflow_tools
            .bindings
            .get(&definition.workflow_tool_id)
            .cloned()
            .expect("durable binding");
        let call = &request.calls[0];
        let invocation_id = crate::WorkflowToolInvocationId::for_call(
            universe_id,
            &session_id,
            request.run_id,
            request.turn_id,
            request.batch_id,
            &call.call_id,
            &binding.binding_fingerprint,
        );
        let promise_id = crate::PromiseId::from_number(1);
        let execution_id =
            crate::workflow_tool_execution_id(&invocation_id, &start.recipe_fingerprint);
        let invocation = WorkflowToolInvocation {
            invocation_id: invocation_id.clone(),
            workflow_tool_id: definition.workflow_tool_id,
            semantic_type: definition.semantic_type,
            schema_revision: definition.schema_revision,
            binding_fingerprint: binding.binding_fingerprint,
            session_universe_id: universe_id,
            session_id,
            run_id: request.run_id,
            turn_id: request.turn_id,
            tool_batch_id: request.batch_id,
            tool_call_id: call.call_id.clone(),
            arguments_ref: call.arguments_ref.clone(),
            execution_context_ref: None,
            completion_promises: Some(std::collections::BTreeMap::from([(
                crate::REPLY_COMPLETION_KEY.to_owned(),
                promise_id.clone(),
            )])),
        };
        let mut result = completed_tool_result(&request);
        result.results[0].effects = vec![crate::workflow_tool_invoke_effect(&invocation)];

        let resumed = drive
            .resume_tool_batch(result, 90)
            .expect("resume start-on-call tool");
        let CoreAgentAction::AppendEvents { events, .. } = &resumed else {
            panic!("expected append");
        };
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].event.kind, crate::event_kind::TOOL_CALL_COMPLETED);
        assert_eq!(events[1].event.kind, crate::event_kind::PROMISE_CREATED);
        assert_eq!(
            events[2].event.kind,
            crate::event_kind::WORKFLOW_TOOL_START_REQUESTED
        );
        commit_action(&mut drive, resumed);

        let recorded = drive
            .state()
            .workflow_tools
            .start_requests
            .get(&invocation_id)
            .expect("durable start intent");
        assert_eq!(recorded, &invocation);
        assert!(drive.state().workflow_tools.bound_invocations.is_empty());
        let promise = drive
            .state()
            .promises
            .promises
            .get(&promise_id)
            .expect("keyed completion promise");
        assert_eq!(
            promise.source,
            crate::PromiseSource::Workflow {
                producer_workflow_id: execution_id.clone(),
                producer_workflow_kind: crate::WORKFLOW_TOOL_EXECUTION_KIND.to_owned(),
                invocation_id: invocation_id.as_str().to_owned(),
                completion_key: crate::REPLY_COMPLETION_KEY.to_owned(),
            }
        );

        // Terminal start failure fails the still-pending keyed promise
        // atomically with the StartFailed fact; retry is a no-op.
        let error_ref = BlobRef::from_bytes(b"start worker unreachable");
        let failed = drive
            .admit_command(
                CoreAgentCommand::FailWorkflowToolStart {
                    invocation_id: invocation_id.clone(),
                    error_ref: error_ref.clone(),
                },
                95,
            )
            .expect("terminal start failure");
        let entries = commit_action(&mut drive, failed);
        assert_eq!(entries.len(), 2);
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::WorkflowTool(crate::WorkflowToolEvent::StartFailed { .. })
        ));
        assert!(matches!(
            entries[1].event,
            CoreAgentEvent::Promise(crate::PromiseEvent::Failed { .. })
        ));
        assert_eq!(
            drive
                .state()
                .promises
                .promises
                .get(&promise_id)
                .expect("failed promise")
                .status,
            crate::PromiseStatus::Failed
        );
        let retry = drive
            .admit_command(
                CoreAgentCommand::FailWorkflowToolStart {
                    invocation_id,
                    error_ref,
                },
                96,
            )
            .expect("idempotent retry");
        assert!(
            !matches!(retry, CoreAgentAction::AppendEvents { .. }),
            "start-failure retry must be a no-op: {retry:?}"
        );
    }

    #[test]
    fn tool_result_promise_effect_creates_pending_run_scoped_promise() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let run_id = request.run_id;
        let resumed = drive
            .resume_tool_batch_outcome(
                ToolBatchOutcome::completed(promise_tool_result(&request, "promise_1")),
                90,
            )
            .expect("resume tool batch");
        let entries = commit_action(&mut drive, resumed);
        assert!(entries.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Promise(crate::PromiseEvent::Created { .. })
        )));

        let promise = drive
            .state()
            .promises
            .promises
            .get(&crate::PromiseId::new("promise_1"))
            .expect("promise in state");
        assert_eq!(promise.status, crate::PromiseStatus::Pending);
        assert_eq!(promise.scope, crate::PromiseScope::Run { run_id });
    }

    fn promise_tool_result_with_ids(
        request: &ToolInvocationBatchRequest,
        numbers: &[u64],
    ) -> ToolInvocationBatchResult {
        let mut result = completed_tool_result(request);
        result.results[0].effects = numbers
            .iter()
            .map(|number| {
                crate::promise_create_effect(
                    &crate::PromiseId::from_number(*number),
                    &crate::PromiseSource::Timer {
                        fire_at_ms: u64::MAX,
                    },
                    None,
                )
            })
            .collect();
        result
    }

    #[test]
    fn tool_batch_promise_base_sits_above_the_cursor_and_the_cursor_follows_the_max() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        assert_eq!(request.promise_id_base, 1);

        // Executors of parallel calls draw from the allocator in any order;
        // every id at or above the base is accepted and the cursor follows
        // the highest one.
        let resumed = drive
            .resume_tool_batch_outcome(
                ToolBatchOutcome::completed(promise_tool_result_with_ids(&request, &[3, 2])),
                90,
            )
            .expect("resume tool batch");
        commit_action(&mut drive, resumed);
        let promises = &drive.state().promises.promises;
        assert!(promises.contains_key(&crate::PromiseId::from_number(2)));
        assert!(promises.contains_key(&crate::PromiseId::from_number(3)));
        assert_eq!(drive.state().id_cursors.last_promise_id, 3);
    }

    #[test]
    fn tool_result_promise_below_the_batch_base_is_an_invariant_violation() {
        let session_id = SessionId::new("session-a");
        let mut state = CoreAgentState::new();
        state.id_cursors.last_promise_id = 5;
        let mut drive = CoreAgentDrive::from_replayed(session_id, state);
        let request = drive_to_single_tool_invocation(&mut drive);
        assert_eq!(request.promise_id_base, 6);

        assert!(
            drive
                .resume_tool_batch_outcome(
                    ToolBatchOutcome::completed(promise_tool_result_with_ids(&request, &[2])),
                    90,
                )
                .is_err(),
            "an id below the batch base could collide with an earlier promise"
        );
        let resumed = drive
            .resume_tool_batch_outcome(
                ToolBatchOutcome::completed(promise_tool_result_with_ids(&request, &[6])),
                90,
            )
            .expect("resume tool batch");
        commit_action(&mut drive, resumed);
        assert_eq!(drive.state().id_cursors.last_promise_id, 6);
    }

    #[test]
    fn tool_result_reusing_a_promise_id_is_an_invariant_violation() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        assert!(
            drive
                .resume_tool_batch_outcome(
                    ToolBatchOutcome::completed(promise_tool_result_with_ids(&request, &[1, 1])),
                    90,
                )
                .is_err()
        );
    }

    #[test]
    fn tool_result_detach_effect_promotes_promise_to_session_scope() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let run_id = request.run_id;
        let promise_id = crate::PromiseId::new("promise_1");
        drive.state.promises.promises.insert(
            promise_id.clone(),
            crate::Promise {
                promise_id: promise_id.clone(),
                source: crate::PromiseSource::Timer {
                    fire_at_ms: u64::MAX,
                },
                scope: crate::PromiseScope::Run { run_id },
                ownership: crate::PromiseOwnership::Model,
                status: crate::PromiseStatus::Pending,
                payload_ref: None,
                error_ref: None,
                deadline_at_ms: None,
            },
        );

        let mut result = completed_tool_result(&request);
        result.results[0].effects = vec![crate::promise_detach_effect(&promise_id)];
        let resumed = drive
            .resume_tool_batch_outcome(ToolBatchOutcome::completed(result), 90)
            .expect("resume tool batch");
        let entries = commit_action(&mut drive, resumed);
        assert!(entries.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Promise(crate::PromiseEvent::Detached { .. })
        )));

        let promise = drive
            .state()
            .promises
            .promises
            .get(&promise_id)
            .expect("promise in state");
        assert_eq!(promise.status, crate::PromiseStatus::Pending);
        assert_eq!(promise.scope, crate::PromiseScope::Session);
    }

    /// Reduce one event as if it had been read back from the log, the way
    /// replay and `resume_appended` do.
    fn recorded(drive: &mut CoreAgentDrive, event: CoreAgentEvent) -> Result<(), DomainError> {
        let entry = CoreAgentEntry {
            position: SessionPosition {
                seq: EventSeq::new(drive.head().map_or(1, |head| head.seq.as_u64() + 1)),
            },
            observed_at_ms: 1_000,
            joins: CoreAgentJoins::default(),
            event,
        };
        crate::core::apply::apply_event(&mut drive.state, &entry)?;
        Ok(())
    }

    fn final_text_result(request: &LlmGenerationRequest) -> LlmGenerationResult {
        LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: vec![message_input(
                ContextMessageRole::Assistant,
                BlobRef::from_bytes(b"answer"),
            )],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: None,
                finish: LlmFinish::Stop,
                usage: None,
                tool_calls: Vec::new(),
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        }
    }

    fn final_answer(drive: &mut CoreAgentDrive, request: &LlmGenerationRequest) {
        let action = drive
            .resume_generation(final_text_result(request), 80)
            .expect("resume generation");
        commit_action(drive, action);
    }

    /// Three finished runs of a user message and an answer: six consumed entries.
    fn session_with_finished_runs(session: &str) -> CoreAgentDrive {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new(session), CoreAgentState::new());
        open_session(&mut drive);
        for _ in 0..3 {
            request_run(&mut drive, BlobRef::from_bytes(b"input"));
            let request = drive_until_generate(&mut drive);
            final_answer(&mut drive, &request);
            for now in 81..120 {
                let action = drive.next_action(now, 64).expect("next action");
                if matches!(action, CoreAgentAction::Idle) {
                    break;
                }
                commit_action(&mut drive, action);
            }
        }
        drive
    }

    fn compaction_requested(
        drive: &CoreAgentDrive,
        covered: Vec<ContextEntryId>,
    ) -> CoreAgentEvent {
        CoreAgentEvent::Context(ContextEvent::CompactionRequested {
            base_revision: drive.state().context.revision,
            trigger: ContextCompactionTrigger::Manual,
            plan: crate::ContextCompactionPlan {
                run_id: None,
                covered_entry_ids: covered,
                trigger: ContextCompactionTrigger::Manual,
                estimated_tokens: None,
            },
        })
    }

    #[test]
    fn a_recorded_compaction_plan_replays_whatever_the_planner_would_choose_today() {
        let drive = session_with_finished_runs("session-recorded-plan");
        let ids = entry_ids(&drive)
            .into_iter()
            .map(ContextEntryId::new)
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 6);
        let planned = crate::core::components::context::standalone_prefix_ids(drive.state());
        assert!(planned.len() < 4, "today's planner keeps recent turns");

        for covered in [
            ids[..4].to_vec(),
            ids.clone(),
            vec![ids[1], ids[3]],
            vec![ids[3], ids[1]],
        ] {
            let mut replayed = CoreAgentDrive::from_replayed(
                SessionId::new("session-recorded-plan"),
                drive.state().clone(),
            );
            let event = compaction_requested(&replayed, covered.clone());
            recorded(&mut replayed, event).expect("a recorded plan is a fact");
            assert_eq!(
                replayed
                    .state()
                    .context
                    .compaction
                    .pending_plan()
                    .unwrap()
                    .covered_entry_ids,
                covered
            );
        }
    }

    #[test]
    fn a_recorded_compaction_plan_must_still_name_entries_it_may_rewrite() {
        let mut drive = session_with_finished_runs("session-plan-structure");
        let mut state = drive.state().clone();
        let event = compaction_requested(&drive, Vec::new());
        recorded(&mut drive, event).expect_err("an empty plan covers nothing");
        let event = compaction_requested(&drive, vec![ContextEntryId::new(999)]);
        recorded(&mut drive, event).expect_err("the plan names an unknown entry");
        assert_eq!(
            drive.state(),
            &state,
            "refused events leave state untouched"
        );

        // Run input that no request has carried yet may never be compacted.
        request_run(&mut drive, BlobRef::from_bytes(b"unconsumed"));
        for now in 200..220 {
            if drive
                .state()
                .runs
                .active
                .as_ref()
                .is_some_and(|run| !run.input_entry_ids.is_empty())
            {
                break;
            }
            let action = drive.next_action(now, 64).expect("next action");
            commit_action(&mut drive, action);
        }
        let input = drive.state().runs.active.as_ref().unwrap().input_entry_ids[0];
        assert!(
            drive
                .state()
                .runs
                .active
                .as_ref()
                .unwrap()
                .input_consumed_by_turn_id
                .is_none()
        );
        state = drive.state().clone();
        let mut event = compaction_requested(&drive, vec![input]);
        if let CoreAgentEvent::Context(ContextEvent::CompactionRequested { plan, .. }) = &mut event
        {
            plan.run_id = Some(state.runs.active.as_ref().unwrap().run_id);
        }
        recorded(&mut drive, event).expect_err("unconsumed run input stays out of a plan");
    }

    #[test]
    fn recorded_config_and_tools_replay_under_a_stricter_admission_policy() {
        let mut below_minimum = config();
        below_minimum.model.api_kind = ProviderApiKind::AnthropicMessages;
        below_minimum.context.compaction = Some(CompactionPolicy::ProviderTriggered {
            compact_threshold_tokens: Some(40_000),
        });
        let mut drive = CoreAgentDrive::from_replayed(
            SessionId::new("session-recorded-config"),
            CoreAgentState::new(),
        );
        assert!(
            drive
                .admit_command(
                    CoreAgentCommand::OpenSession {
                        config: below_minimum.clone()
                    },
                    10
                )
                .is_err(),
            "admission still applies the threshold"
        );
        recorded(
            &mut drive,
            CoreAgentEvent::Lifecycle(crate::CoreAgentLifecycleEvent::Opened {
                config: below_minimum.clone(),
            }),
        )
        .expect("a recorded document is a fact");
        recorded(
            &mut drive,
            CoreAgentEvent::Lifecycle(crate::CoreAgentLifecycleEvent::ConfigChanged {
                config: below_minimum.clone(),
                revision: 1,
            }),
        )
        .expect("a recorded update is a fact");

        let mut moved_provider = below_minimum;
        moved_provider.model.provider_id = "another-provider".to_owned();
        recorded(
            &mut drive,
            CoreAgentEvent::Lifecycle(crate::CoreAgentLifecycleEvent::ConfigChanged {
                config: moved_provider,
                revision: 2,
            }),
        )
        .expect_err("retained context stays on the provider it belongs to");

        let mut mismatched = test_tool_spec("recorded");
        mismatched.id = ToolId::new("renamed");
        let tools = std::collections::BTreeMap::from([(ToolId::new("recorded"), mismatched)]);
        assert!(
            drive
                .admit_command(
                    CoreAgentCommand::ReplaceTools {
                        expected_revision: None,
                        tools: tools.clone()
                    },
                    10
                )
                .is_err(),
            "admission still validates the tool map"
        );
        recorded(
            &mut drive,
            CoreAgentEvent::ToolConfig(crate::ToolConfigEvent::ToolsReplaced {
                base_revision: 0,
                tools,
            }),
        )
        .expect("a recorded tool map is a fact");
        recorded(
            &mut drive,
            CoreAgentEvent::ToolConfig(crate::ToolConfigEvent::ToolsPatched {
                base_revision: 1,
                patch: crate::ToolPatch {
                    upsert: Vec::new(),
                    remove: vec![ToolId::new("already-gone")],
                },
            }),
        )
        .expect("a recorded patch is a fact");
        recorded(
            &mut drive,
            CoreAgentEvent::ToolConfig(crate::ToolConfigEvent::ToolsPatched {
                base_revision: 1,
                patch: crate::ToolPatch {
                    upsert: Vec::new(),
                    remove: Vec::new(),
                },
            }),
        )
        .expect_err("tool events still follow the revision chain");
    }

    #[test]
    fn a_recorded_run_replays_a_config_that_admission_now_refuses() {
        let mut drive = CoreAgentDrive::from_replayed(
            SessionId::new("session-recorded-run"),
            CoreAgentState::new(),
        );
        let mut anthropic = config();
        anthropic.model.api_kind = ProviderApiKind::AnthropicMessages;
        open_session_with_config(&mut drive, anthropic);
        let run_config = RunConfig {
            processing_tier: Some(crate::ModelProcessingTier::Flex),
            tool_choice: Some(ToolChoice::Specific {
                tool_id: ToolId::new("no_longer_active"),
            }),
            ..RunConfig::default()
        };
        assert!(
            drive
                .admit_command(
                    request_run_command(
                        None,
                        user_input(BlobRef::from_bytes(b"input")),
                        run_config.clone(),
                    ),
                    20
                )
                .is_err(),
            "admission still applies the provider rules"
        );
        let accepted = |run_config: RunConfig, run_id: u64| {
            CoreAgentEvent::Run(RunEvent::Accepted(crate::AcceptedRunEvent {
                run_id: RunId::new(run_id),
                submission_id: None,
                source: crate::RunSource::Input {
                    input: user_input(BlobRef::from_bytes(b"input")),
                },
                run_config,
                model_facts: crate::RunModelFacts {
                    input_limit_tokens: Some(0),
                    ..Default::default()
                },
                config_revision: 0,
                notify_on_terminal: Vec::new(),
                requested_by: None,
            }))
        };
        recorded(&mut drive, accepted(run_config, 1)).expect("a recorded run is a fact");
        let mut other_provider = config();
        other_provider.model.provider_id = "another-provider".to_owned();
        let moved = RunConfig {
            model_override: Some(other_provider.model),
            ..RunConfig::default()
        };
        recorded(&mut drive, accepted(moved, 2))
            .expect_err("a run cannot move to another provider");
    }

    /// A model-owned, run-scoped pending promise and a batch of three calls that
    /// control it, the shape that takes the unit path through `concurrency.await`.
    fn promise_control_batch(
        drive: &mut CoreAgentDrive,
        first: &str,
        second: &str,
    ) -> (ToolInvocationBatchRequest, crate::PromiseId) {
        open_session(drive);
        let specs = [first, second, "await"].map(test_tool_spec);
        let install = drive
            .admit_command(
                CoreAgentCommand::ReplaceTools {
                    expected_revision: Some(drive.state().tooling.revision),
                    tools: specs
                        .into_iter()
                        .map(|spec| (spec.id.clone(), spec))
                        .collect(),
                },
                15,
            )
            .expect("replace tools");
        commit_action(drive, install);
        request_run(drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(drive);
        let run_id = generation.run_id;
        let observed = |tool: &str| ObservedToolCall {
            call_id: crate::ToolCallId::new(format!("call_{tool}")),
            target: Some(test_tool_id(tool).into()),
            tool_name: ToolName::new(tool),
            provider_kind: None,
            arguments_ref: BlobRef::from_bytes(tool.as_bytes()),
            native_call_ref: None,
        };
        let request = drive_until_tool_batch_request_with_calls(
            drive,
            generation,
            vec![observed(first), observed(second), observed("await")],
        );
        insert_wait_promise(drive, run_id);
        (request, crate::PromiseId::new(WAIT_PROMISE_ID))
    }

    fn promise_control_outcome(
        request: &ToolInvocationBatchRequest,
        effects: [ToolEffect; 2],
    ) -> ToolBatchOutcome {
        let [first, second] = effects;
        ToolBatchOutcome::Parked {
            batch_id: request.batch_id,
            call_id: request.calls[2].call_id.clone(),
            completed_results: [(0, first), (1, second)]
                .into_iter()
                .map(|(index, effect)| {
                    let call_id = &request.calls[index].call_id;
                    ToolInvocationResult {
                        attachments: Vec::new(),
                        duration_ms: None,
                        output_bytes: None,
                        truncated: false,
                        call_id: call_id.clone(),
                        status: ToolCallStatus::Succeeded,
                        output_ref: Some(BlobRef::from_bytes(call_id.as_str().as_bytes())),
                        model_visible_context_entries: Vec::new(),
                        error_ref: None,
                        effects: vec![effect],
                    }
                })
                .collect(),
            spec: wait_await_spec(),
        }
    }

    fn promise_terminal_events(entries: &[CoreAgentEntry]) -> Vec<&crate::PromiseEvent> {
        entries
            .iter()
            .filter_map(|entry| match &entry.event {
                CoreAgentEvent::Promise(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn cancel_then_detach_in_one_result_commits_only_the_cancel() {
        let mut drive = CoreAgentDrive::from_replayed(
            SessionId::new("session-cancel-detach"),
            CoreAgentState::new(),
        );
        let (request, promise_id) = promise_control_batch(&mut drive, "cancel", "detach");
        let outcome = promise_control_outcome(
            &request,
            [
                crate::promise_cancel_effect(&promise_id),
                crate::promise_detach_effect(&promise_id),
            ],
        );

        let action = drive
            .resume_tool_batch_outcome(outcome, 90)
            .expect("the detach of a promise cancelled in the same result is dropped");
        let entries = commit_action(&mut drive, action);

        assert_eq!(
            promise_terminal_events(&entries),
            vec![&crate::PromiseEvent::Cancelled {
                promise_id: promise_id.clone()
            }]
        );
        assert_eq!(
            drive.state().promises.promises[&promise_id].status,
            PromiseStatus::Cancelled
        );
    }

    #[test]
    fn detach_then_cancel_in_one_result_keeps_both_events_and_ends_cancelled() {
        let mut drive = CoreAgentDrive::from_replayed(
            SessionId::new("session-detach-cancel"),
            CoreAgentState::new(),
        );
        let (request, promise_id) = promise_control_batch(&mut drive, "detach", "cancel");
        let outcome = promise_control_outcome(
            &request,
            [
                crate::promise_detach_effect(&promise_id),
                crate::promise_cancel_effect(&promise_id),
            ],
        );

        let action = drive
            .resume_tool_batch_outcome(outcome, 90)
            .expect("the reverse order is a valid log");
        let entries = commit_action(&mut drive, action);

        assert_eq!(
            promise_terminal_events(&entries),
            vec![
                &crate::PromiseEvent::Detached {
                    promise_id: promise_id.clone()
                },
                &crate::PromiseEvent::Cancelled {
                    promise_id: promise_id.clone()
                },
            ]
        );
        assert_eq!(
            drive.state().promises.promises[&promise_id].status,
            PromiseStatus::Cancelled
        );
    }

    #[test]
    fn a_batch_the_reducer_refuses_is_returned_as_an_error_before_anything_is_appended() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session-dry-run"), CoreAgentState::new());
        let (_, promise_id) = promise_control_batch(&mut drive, "cancel", "detach");
        let before = drive.state().clone();
        let head = drive.head().cloned();
        // No proposal builder emits this today. It stands in for any builder that
        // checks less than the reducer, because only the reducer has the last word.
        let refused = vec![
            CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Promise(crate::PromiseEvent::Cancelled {
                    promise_id: promise_id.clone(),
                }),
            ),
            CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Promise(crate::PromiseEvent::Detached {
                    promise_id: promise_id.clone(),
                }),
            ),
        ];

        let error = drive
            .append_action(refused, 90)
            .expect_err("the second event is refused after the first applies");

        assert!(matches!(
            error,
            CoreAgentDriveError::Domain(DomainError::InvariantViolation(_))
        ));
        assert_eq!(drive.state(), &before, "the dry run leaves state untouched");
        assert_eq!(drive.head().cloned(), head);
    }

    #[test]
    fn run_terminal_cascade_skips_session_scoped_promises() {
        let mut state = CoreAgentState::new();
        let run_id = crate::RunId::new(1);
        let promise_id = crate::PromiseId::new("promise_1");
        state.promises.promises.insert(
            promise_id.clone(),
            crate::Promise {
                promise_id: promise_id.clone(),
                source: crate::PromiseSource::Timer {
                    fire_at_ms: u64::MAX,
                },
                scope: crate::PromiseScope::Session,
                ownership: crate::PromiseOwnership::Model,
                status: crate::PromiseStatus::Pending,
                payload_ref: None,
                error_ref: None,
                deadline_at_ms: None,
            },
        );
        let proposals = with_run_terminal_side_effects(
            &state,
            vec![CoreAgentEventProposal::new(
                CoreAgentJoins {
                    run_id: Some(run_id),
                    ..CoreAgentJoins::default()
                },
                CoreAgentEvent::Run(RunEvent::Completed {
                    run_id,
                    output: None,
                }),
            )],
        );

        assert_eq!(proposals.len(), 1);
    }

    #[test]
    fn promise_control_argument_facts_join_only_requested_state() {
        let mut state = CoreAgentState::new();
        state.promises.promises.insert(
            crate::PromiseId::new("promise_1"),
            crate::Promise {
                promise_id: crate::PromiseId::new("promise_1"),
                source: crate::PromiseSource::Timer { fire_at_ms: 10 },
                scope: crate::PromiseScope::Run {
                    run_id: RunId::new(4),
                },
                ownership: crate::PromiseOwnership::Model,
                status: crate::PromiseStatus::Pending,
                payload_ref: None,
                error_ref: None,
                deadline_at_ms: None,
            },
        );
        let request = ToolInvocationBatchRequest {
            vfs_working_directory: None,
            session_id: SessionId::new("session-a"),
            run_id: RunId::new(4),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            workspace_attachments: Vec::new(),
            active_environment_id: None,
            environment_policy: None,
            subagents_policy: None,
            code_mode_policy: None,
            calls: vec![
                ToolInvocationRequest {
                    builtin: None,
                    call_id: crate::ToolCallId::new("cancel"),
                    tool_id: Some(ToolId::new("concurrency.cancel")),
                    tool_name: ToolName::new("cancel"),
                    arguments_ref: BlobRef::from_bytes(b"cancel"),
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                },
                ToolInvocationRequest {
                    builtin: None,
                    call_id: crate::ToolCallId::new("detach-invalid"),
                    tool_id: Some(ToolId::new("concurrency.detach")),
                    tool_name: ToolName::new("detach"),
                    arguments_ref: BlobRef::from_bytes(b"detach"),
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                },
            ],
        };
        let joined = attach_promise_control_runtime(
            &state,
            request,
            crate::PromiseControlArgumentFacts {
                version: crate::PromiseControlArgumentFacts::VERSION,
                calls: vec![
                    crate::PromiseControlArgumentCallFacts::Parsed {
                        call_id: crate::ToolCallId::new("cancel"),
                        promise_ids: vec![
                            crate::PromiseId::new("promise_1"),
                            crate::PromiseId::new("promise_99"),
                        ],
                    },
                    crate::PromiseControlArgumentCallFacts::Invalid {
                        call_id: crate::ToolCallId::new("detach-invalid"),
                    },
                ],
            },
        )
        .expect("join promise controls");

        let controls = &joined.calls[0]
            .promise_control
            .as_ref()
            .expect("cancel runtime")
            .controls;
        assert_eq!(controls.len(), 2);
        assert!(matches!(
            controls[0].state,
            crate::PromiseControlStateRuntime::Known {
                ownership: crate::PromiseOwnership::Model,
                scope: crate::PromiseScope::Run { run_id },
                promise_status: crate::PromiseStatus::Pending,
            } if run_id == RunId::new(4)
        ));
        assert_eq!(
            controls[1].state,
            crate::PromiseControlStateRuntime::Unknown
        );
        assert!(joined.calls[1].promise_control.is_none());
    }

    #[test]
    fn resolve_promise_is_first_writer_wins_and_rejects_unknown_ids() {
        let session_id = SessionId::new("session-a");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = drive_to_single_tool_invocation(&mut drive);
        let resumed = drive
            .resume_tool_batch_outcome(
                ToolBatchOutcome::completed(promise_tool_result(&request, "promise_1")),
                90,
            )
            .expect("resume tool batch");
        commit_action(&mut drive, resumed);

        let payload_ref = BlobRef::from_bytes(b"child output");
        let resolve = drive
            .admit_command(
                CoreAgentCommand::ResolvePromise {
                    promise_id: crate::PromiseId::new("promise_1"),
                    resolution: crate::PromiseResolution::Resolved {
                        payload_ref: Some(payload_ref.clone()),
                    },
                },
                91,
            )
            .expect("resolve promise");
        commit_action(&mut drive, resolve);
        let promise = drive
            .state()
            .promises
            .promises
            .get(&crate::PromiseId::new("promise_1"))
            .expect("promise in state");
        assert_eq!(promise.status, crate::PromiseStatus::Resolved);
        assert_eq!(promise.payload_ref.as_ref(), Some(&payload_ref));

        // First writer wins: a late conflicting delivery is a no-op.
        let late = drive
            .admit_command(
                CoreAgentCommand::ResolvePromise {
                    promise_id: crate::PromiseId::new("promise_1"),
                    resolution: crate::PromiseResolution::Failed { error_ref: None },
                },
                92,
            )
            .expect("late delivery");
        assert!(
            !matches!(late, CoreAgentAction::AppendEvents { .. }),
            "late resolution must be a no-op: {late:?}"
        );
        assert_eq!(
            drive
                .state()
                .promises
                .promises
                .get(&crate::PromiseId::new("promise_1"))
                .expect("promise")
                .status,
            crate::PromiseStatus::Resolved
        );

        let unknown = drive
            .admit_command(
                CoreAgentCommand::ResolvePromise {
                    promise_id: crate::PromiseId::new("promise_99"),
                    resolution: crate::PromiseResolution::Cancelled,
                },
                93,
            )
            .expect_err("unknown promise must be rejected");
        let CoreAgentDriveError::Command(CommandError::Rejected(rejection)) = unknown else {
            panic!("expected command rejection, got: {unknown:?}");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::UnknownReference);
    }

    fn install_test_tools(drive: &mut CoreAgentDrive, tool_names: &[&str]) {
        let tools = tool_names
            .iter()
            .map(|tool_name| {
                let spec = test_tool_spec(tool_name);
                (spec.id.clone(), spec)
            })
            .collect();
        let action = drive
            .admit_command(
                CoreAgentCommand::ReplaceTools {
                    expected_revision: Some(drive.state().tooling.revision),
                    tools,
                },
                15,
            )
            .expect("replace tools");
        commit_action(drive, action);
    }

    fn two_call_tool_batch(
        drive: &mut CoreAgentDrive,
        session_config: SessionConfig,
    ) -> ToolInvocationBatchRequest {
        open_session_with_config(drive, session_config);
        install_test_tools(drive, &["tool_a", "tool_b"]);
        request_run(drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(drive);
        drive_until_tool_batch_request_with_calls(
            drive,
            generation,
            vec![
                ObservedToolCall {
                    call_id: crate::ToolCallId::new("call_a"),
                    target: Some(ToolId::new("tool_a").into()),
                    tool_name: ToolName::new("tool_a"),
                    provider_kind: None,
                    arguments_ref: BlobRef::from_bytes(br#"{"a":true}"#),
                    native_call_ref: None,
                },
                ObservedToolCall {
                    call_id: crate::ToolCallId::new("call_b"),
                    target: Some(ToolId::new("tool_b").into()),
                    tool_name: ToolName::new("tool_b"),
                    provider_kind: None,
                    arguments_ref: BlobRef::from_bytes(br#"{"b":true}"#),
                    native_call_ref: None,
                },
            ],
        )
    }

    fn per_call_result(
        call_id: &crate::ToolCallId,
        status: ToolCallStatus,
        effects: Vec<ToolEffect>,
    ) -> ToolInvocationResult {
        let content_ref = BlobRef::from_bytes(call_id.as_str().as_bytes());
        ToolInvocationResult {
            attachments: Vec::new(),
            duration_ms: None,
            output_bytes: None,
            truncated: false,
            call_id: call_id.clone(),
            status,
            output_ref: (status == ToolCallStatus::Succeeded).then(|| content_ref.clone()),
            model_visible_context_entries: vec![ToolInvocationResult::tool_result_context_entry(
                call_id,
                status,
                content_ref.clone(),
            )],
            error_ref: (status != ToolCallStatus::Succeeded).then_some(content_ref),
            effects,
        }
    }

    #[test]
    fn per_call_resumes_complete_a_batch_progressively() {
        let session_id = SessionId::new("session-per-call");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = two_call_tool_batch(&mut drive, config());
        assert_eq!(request.calls.len(), 2);

        // First call completes on its own; its sibling stays pending and the
        // batch stays active.
        let first = drive
            .resume_tool_call(
                request.batch_id,
                per_call_result(
                    &request.calls[0].call_id,
                    ToolCallStatus::Succeeded,
                    Vec::new(),
                ),
                121,
            )
            .expect("resume first call");
        commit_action(&mut drive, first);
        let active_run = drive.state().runs.active.as_ref().expect("active run");
        let batch = active_run
            .tool_batches
            .get(&request.batch_id)
            .expect("active batch");
        assert_eq!(batch.calls[0].status, ToolCallStatus::Succeeded);
        assert_eq!(batch.calls[1].status, ToolCallStatus::Pending);
        assert_eq!(active_run.active_tool_batch_id, Some(request.batch_id));

        // A duplicate completion for the first call is rejected without
        // touching the sibling.
        drive
            .resume_tool_call(
                request.batch_id,
                per_call_result(
                    &request.calls[0].call_id,
                    ToolCallStatus::Succeeded,
                    Vec::new(),
                ),
                122,
            )
            .expect_err("completed call cannot complete again");

        // The second call fails terminally; the completed sibling result is
        // untouched and the batch completes once every call is terminal.
        let second = drive
            .resume_tool_call(
                request.batch_id,
                per_call_result(
                    &request.calls[1].call_id,
                    ToolCallStatus::Failed,
                    Vec::new(),
                ),
                123,
            )
            .expect("resume second call");
        commit_action(&mut drive, second);
        for observed_at_ms in 124..140 {
            let action = drive.next_action(observed_at_ms, 64).expect("next action");
            if matches!(
                action,
                CoreAgentAction::GenerateLlm { .. } | CoreAgentAction::Idle
            ) {
                break;
            }
            commit_action(&mut drive, action);
        }
        let active_run = drive.state().runs.active.as_ref().expect("active run");
        let completed = active_run
            .completed_tool_batches
            .get(&request.batch_id)
            .expect("completed batch");
        assert_eq!(completed.results.len(), 2);
        assert_eq!(completed.results[0].status, ToolCallStatus::Succeeded);
        assert_eq!(completed.results[1].status, ToolCallStatus::Failed);
        assert_ne!(active_run.active_tool_batch_id, Some(request.batch_id));
    }

    #[test]
    fn a_tool_event_accepts_a_promise_cursor_at_its_limit() {
        let session_id = SessionId::new("session-cursor-limit");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = two_call_tool_batch(&mut drive, config());
        drive.state.id_cursors.last_promise_id = u64::MAX;

        let result = drive
            .resume_tool_call(
                request.batch_id,
                per_call_result(
                    &request.calls[0].call_id,
                    ToolCallStatus::Succeeded,
                    Vec::new(),
                ),
                90,
            )
            .expect("result");
        commit_action(&mut drive, result);
        let CoreAgentAction::InvokeTools {
            request: redispatch,
        } = drive.next_action(91, 64).expect("next action")
        else {
            panic!("expected the pending call again");
        };
        assert_eq!(redispatch.promise_id_base, u64::MAX);
    }

    /// Runtime-measured per-call durations recorded by the execution
    /// activity survive on the stored tool results, where analytics and
    /// projections read them back per call.
    #[test]
    fn per_call_results_retain_runtime_durations() {
        let session_id = SessionId::new("session-durations");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = two_call_tool_batch(&mut drive, config());

        let mut first = per_call_result(
            &request.calls[0].call_id,
            ToolCallStatus::Succeeded,
            Vec::new(),
        );
        first.duration_ms = Some(400);
        let first = drive
            .resume_tool_call(request.batch_id, first, 121)
            .expect("resume first call");
        commit_action(&mut drive, first);

        let mut second = per_call_result(
            &request.calls[1].call_id,
            ToolCallStatus::Succeeded,
            Vec::new(),
        );
        second.duration_ms = Some(600);
        let second = drive
            .resume_tool_call(request.batch_id, second, 122)
            .expect("resume second call");
        commit_action(&mut drive, second);

        loop {
            let action = drive.next_action(140, 64).expect("next action");
            if matches!(
                action,
                CoreAgentAction::GenerateLlm { .. } | CoreAgentAction::Idle
            ) {
                break;
            }
            commit_action(&mut drive, action);
        }
        let active_run = drive.state().runs.active.as_ref().expect("active run");
        let completed_batch = active_run
            .completed_tool_batches
            .get(&request.batch_id)
            .expect("completed batch");
        assert_eq!(completed_batch.results[0].duration_ms, Some(400));
        assert_eq!(completed_batch.results[1].duration_ms, Some(600));
    }

    #[test]
    fn per_call_environment_selection_stays_exclusive_across_resumes() {
        let session_id = SessionId::new("session-per-call-environment");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let mut session_config = config();
        session_config.features.environments = Some(crate::EnvironmentsFeature {
            selection: true,
            ..crate::EnvironmentsFeature::default()
        });
        let request = two_call_tool_batch(&mut drive, session_config);
        let activate_effect =
            crate::environment_activate_effect(&crate::EnvironmentId::new("environment-a"));

        let first = drive
            .resume_tool_call(
                request.batch_id,
                per_call_result(
                    &request.calls[0].call_id,
                    ToolCallStatus::Succeeded,
                    vec![activate_effect.clone()],
                ),
                121,
            )
            .expect("first selection effect is admitted");
        commit_action(&mut drive, first);

        // The exclusivity invariant spans the whole batch: a second selection
        // effect arriving through a later per-call resume must be rejected.
        let error = drive
            .resume_tool_call(
                request.batch_id,
                per_call_result(
                    &request.calls[1].call_id,
                    ToolCallStatus::Succeeded,
                    vec![activate_effect],
                ),
                122,
            )
            .expect_err("second selection effect in the same batch is rejected");
        assert!(matches!(
            error,
            CoreAgentDriveError::Domain(DomainError::InvariantViolation(_))
        ));
    }

    fn runtime_inject_mcp_tool(name: &str, approval: crate::RemoteMcpApprovalPolicy) -> ToolSpec {
        ToolSpec {
            id: ToolId::new(name),
            execution: Default::default(),
            kind: ToolKind::RemoteMcp(crate::RemoteMcpToolSpec {
                environment: None,
                server_id: "echo".to_owned(),
                record_revision: 1,
                server_label: "echo".to_owned(),
                description_ref: None,
                allowed_tools: Some(vec!["hello".to_owned()]),
                execution: crate::RemoteMcpExecution::Runtime,
                exposure: crate::RemoteMcpExposure::Inject,
                approval,
                defer_loading: None,
            }),
            parallelism: ToolParallelism::ParallelSafe,
        }
    }

    fn observed_call(call_id: &str, tool_name: &str) -> ObservedToolCall {
        let tool_id = test_tool_id(tool_name);
        let target = if tool_name == "mcp_echo__hello" {
            crate::ResolvedToolTarget::Mcp {
                server_tool_id: tool_id,
                server_label: "echo".into(),
                remote_name: "hello".into(),
            }
        } else {
            tool_id.into()
        };
        ObservedToolCall {
            call_id: crate::ToolCallId::new(call_id),
            target: Some(target),
            tool_name: ToolName::new(tool_name),
            provider_kind: None,
            arguments_ref: BlobRef::from_bytes(b"{}"),
            native_call_ref: None,
        }
    }

    /// One model turn mixing an ordinary tool with two injected runtime MCP
    /// calls whose server requires approval for every call.
    fn mixed_runtime_mcp_batch(drive: &mut CoreAgentDrive) -> ToolInvocationBatchRequest {
        open_session(drive);
        let tool_a = test_tool_spec("tool_a");
        let mcp = runtime_inject_mcp_tool("mcp_echo", crate::RemoteMcpApprovalPolicy::Always);
        let tools = BTreeMap::from([(tool_a.id.clone(), tool_a), (mcp.id.clone(), mcp)]);
        let action = drive
            .admit_command(
                CoreAgentCommand::ReplaceTools {
                    expected_revision: Some(drive.state().tooling.revision),
                    tools,
                },
                15,
            )
            .expect("replace tools");
        commit_action(drive, action);
        request_run(drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(drive);
        drive_until_tool_batch_request_with_calls(
            drive,
            generation,
            vec![
                observed_call("call_a", "tool_a"),
                observed_call("call_m1", "mcp_echo__hello"),
                observed_call("call_m2", "mcp_echo__hello"),
            ],
        )
    }

    fn runtime_mcp_approval(call_id: &crate::ToolCallId) -> crate::RuntimeMcpApprovalRequest {
        crate::RuntimeMcpApprovalRequest {
            call_id: call_id.clone(),
            subject: crate::InteractionSubject::McpToolCall {
                server_id: "echo".to_owned(),
                server_label: "echo".to_owned(),
                tool_name: "hello".to_owned(),
                arguments_ref: BlobRef::from_bytes(b"{}"),
            },
        }
    }

    fn decide_runtime_mcp_approval(
        drive: &mut CoreAgentDrive,
        _run_id: RunId,
        number: u64,
        decision: crate::InteractionAction,
        observed_at_ms: u64,
    ) {
        let action = drive
            .admit_command(
                CoreAgentCommand::RespondInteraction(crate::InteractionResponseCommand {
                    interaction_id: crate::InteractionId::new(format!("interaction_{number}")),
                    action: decision,
                    note: None,
                    responded_by: None,
                    values: Default::default(),
                    delivery: None,
                    response: None,
                }),
                observed_at_ms,
            )
            .expect("decide approval");
        commit_action(drive, action);
    }

    fn next_tool_batch_dispatch(
        drive: &mut CoreAgentDrive,
        from_ms: u64,
    ) -> ToolInvocationBatchRequest {
        for observed_at_ms in from_ms..from_ms + 20 {
            match drive.next_action(observed_at_ms, 64).expect("next action") {
                CoreAgentAction::InvokeTools { request } => return request,
                action @ CoreAgentAction::AppendEvents { .. } => {
                    commit_action(drive, action);
                }
                other => panic!("unexpected action before tool batch re-dispatch: {other:?}"),
            }
        }
        panic!("drive did not re-dispatch the tool batch");
    }

    fn injected_decision(call: &ToolInvocationRequest) -> Option<bool> {
        match &call.remote_mcp {
            Some(crate::RemoteMcpCallRuntime::Injected {
                target,
                remote_tool_name,
                approval_decision,
            }) => {
                assert_eq!(target.server_id, "echo");
                assert_eq!(target.approval, crate::RemoteMcpApprovalPolicy::Always);
                assert_eq!(remote_tool_name, "hello");
                *approval_decision
            }
            other => panic!("injected call must carry runtime MCP routing, got {other:?}"),
        }
    }

    #[test]
    fn batch_requests_carry_runtime_mcp_routing_for_every_call_that_needs_it() {
        let session_id = SessionId::new("session-mixed-runtime-mcp-routing");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = mixed_runtime_mcp_batch(&mut drive);

        assert_eq!(request.calls.len(), 3);
        assert!(request.calls[0].remote_mcp.is_none());
        assert_eq!(injected_decision(&request.calls[1]), None);
        assert_eq!(injected_decision(&request.calls[2]), None);
    }

    #[test]
    fn ungated_calls_commit_and_the_gated_set_parks_once_and_redispatches_alone() {
        let session_id = SessionId::new("session-mixed-runtime-mcp-approvals");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = mixed_runtime_mcp_batch(&mut drive);
        let run_id = request.run_id;

        // The ungated sibling commits first, and the group's gated calls park
        // together when its window drains.
        let sibling = drive
            .resume_tool_call(
                request.batch_id,
                per_call_result(
                    &request.calls[0].call_id,
                    ToolCallStatus::Succeeded,
                    Vec::new(),
                ),
                89,
            )
            .expect("sibling result");
        commit_action(&mut drive, sibling);
        let parked = drive
            .request_runtime_mcp_approvals(
                request.batch_id,
                vec![
                    runtime_mcp_approval(&request.calls[1].call_id),
                    runtime_mcp_approval(&request.calls[2].call_id),
                ],
                90,
            )
            .expect("park on approvals");
        commit_action(&mut drive, parked);

        let run = drive.state().runs.active.as_ref().expect("active run");
        assert_eq!(run.status, RunStatus::Parked);
        assert_eq!(run.open_interactions().count(), 2);
        let batch = run
            .tool_batches
            .get(&request.batch_id)
            .expect("active batch");
        assert_eq!(batch.calls[0].status, ToolCallStatus::Succeeded);
        assert_eq!(batch.calls[1].status, ToolCallStatus::Pending);
        assert_eq!(batch.calls[2].status, ToolCallStatus::Pending);
        // A parked run asks the runtime for nothing.
        assert!(matches!(
            drive.next_action(91, 64).expect("next action"),
            CoreAgentAction::Idle
        ));

        // Decisions land one at a time; the run unparks only once the set is
        // complete.
        decide_runtime_mcp_approval(&mut drive, run_id, 1, crate::InteractionAction::Accept, 92);
        assert_eq!(
            drive
                .state()
                .runs
                .active
                .as_ref()
                .expect("active run")
                .status,
            RunStatus::Parked
        );
        assert!(matches!(
            drive.next_action(93, 64).expect("next action"),
            CoreAgentAction::Idle
        ));
        decide_runtime_mcp_approval(&mut drive, run_id, 2, crate::InteractionAction::Decline, 94);

        // The re-dispatch is the same batch, carries only the pending calls,
        // and pins each decision onto its call's routing facts.
        let redispatch = next_tool_batch_dispatch(&mut drive, 95);
        assert_eq!(redispatch.batch_id, request.batch_id);
        assert_eq!(redispatch.promise_id_base, request.promise_id_base);
        assert_eq!(
            redispatch
                .calls
                .iter()
                .map(|call| call.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["call_m1", "call_m2"]
        );
        assert_eq!(injected_decision(&redispatch.calls[0]), Some(true));
        assert_eq!(injected_decision(&redispatch.calls[1]), Some(false));
    }

    #[test]
    fn runtime_mcp_approval_park_requires_pending_calls_of_the_active_batch() {
        let session_id = SessionId::new("session-mixed-runtime-mcp-park-guards");
        let mut drive = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        let request = mixed_runtime_mcp_batch(&mut drive);

        let empty = drive
            .request_runtime_mcp_approvals(request.batch_id, Vec::new(), 90)
            .expect_err("an empty gated set must not park the run");
        assert!(matches!(
            empty,
            CoreAgentDriveError::Domain(DomainError::InvariantViolation(_))
        ));
        let unknown = drive
            .request_runtime_mcp_approvals(
                request.batch_id,
                vec![runtime_mcp_approval(&crate::ToolCallId::new(
                    "call_unknown",
                ))],
                90,
            )
            .expect_err("an unknown call must not park the run");
        assert!(matches!(
            unknown,
            CoreAgentDriveError::Domain(DomainError::InvariantViolation(_))
        ));
        let duplicate = drive
            .request_runtime_mcp_approvals(
                request.batch_id,
                vec![
                    runtime_mcp_approval(&request.calls[1].call_id),
                    runtime_mcp_approval(&request.calls[1].call_id),
                ],
                90,
            )
            .expect_err("a call may be gated once per park");
        assert!(matches!(
            duplicate,
            CoreAgentDriveError::Domain(DomainError::InvariantViolation(_))
        ));
    }
    #[test]
    fn builtin_calls_replay_with_internal_identity_and_original_turn_inputs() {
        let session_id = SessionId::new("builtin-replay");
        let mut drive = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let mut session_config = config();
        session_config.model = ModelSelection {
            api_kind: ProviderApiKind::AnthropicMessages,
            provider_id: "anthropic".into(),
            model: "claude-base".into(),
        };
        open_session_with_config(&mut drive, session_config);
        let spec = crate::BuiltinToolSpec {
            settings: serde_json::json!({"one_shot":true}),
        };
        let tool = ToolSpec {
            id: ToolId::new("env.run_process"),
            kind: ToolKind::Builtin(spec.clone()),
            parallelism: ToolParallelism::Exclusive,
            execution: Default::default(),
        };
        let action = drive
            .admit_command(
                CoreAgentCommand::ReplaceTools {
                    expected_revision: Some(0),
                    tools: BTreeMap::from([(tool.id.clone(), tool)]),
                },
                11,
            )
            .unwrap();
        commit_action(&mut drive, action);
        let override_model = ModelSelection {
            api_kind: ProviderApiKind::AnthropicMessages,
            provider_id: "anthropic".into(),
            model: "claude-test".into(),
        };
        let action = drive
            .admit_command(
                request_run_command(
                    None,
                    user_input(BlobRef::from_bytes(b"input")),
                    RunConfig {
                        model_override: Some(override_model.clone()),
                        ..Default::default()
                    },
                ),
                20,
            )
            .unwrap();
        commit_action(&mut drive, action);
        let generation = drive_until_generate(&mut drive);
        let checkpoint = serde_json::to_vec(drive.state()).unwrap();
        let native_call = BlobRef::from_bytes(
            br#"{"type":"tool_use","name":"Bash","input":{"command":"echo hello"}}"#,
        );
        let call = ObservedToolCall {
            call_id: crate::ToolCallId::new("call-bash"),
            target: Some(ToolId::new("env.run_process").into()),
            tool_name: ToolName::new("Bash"),
            provider_kind: Some("tool_use".into()),
            arguments_ref: BlobRef::from_bytes(br#"{"command":"echo hello"}"#),
            native_call_ref: Some(native_call.clone()),
        };
        let mut unknown = call.clone();
        unknown.call_id = crate::ToolCallId::new("unknown-alias");
        unknown.tool_name = ToolName::new("exec_command");
        unknown.target = None;
        let action = drive
            .resume_generation(
                LlmGenerationResult {
                    run_id: generation.run_id,
                    turn_id: generation.turn_id,
                    status: LlmGenerationStatus::Succeeded,
                    failure_ref: None,
                    rejected_entry_ids: Vec::new(),
                    context_entries: vec![ContextEntryInput {
                        kind: ContextEntryKind::ToolCall {
                            call_id: call.call_id.clone(),
                            name: call.tool_name.clone(),
                        },
                        content: crate::ContentRef {
                            content_ref: native_call.clone(),
                            media_type: Some("application/json".into()),
                            provider_kind: Some("tool_use".into()),
                        },

                        origin: None,

                        provenance_ref: None,
                        preview: None,
                        token_estimate: None,
                    }],
                    facts: LlmGenerationFacts {
                        duration_ms: None,
                        provider_response_id: None,
                        finish: LlmFinish::ToolCalls,
                        usage: None,
                        tool_calls: vec![call.clone(), unknown],
                        approval_requests: Vec::new(),
                        context_token_estimate: None,
                    },
                },
                30,
            )
            .unwrap();
        let mut events = commit_action(&mut drive, action);
        let request = loop {
            match drive.next_action(31, 64).unwrap() {
                CoreAgentAction::InvokeTools { request } => break request,
                action => events.extend(commit_action(&mut drive, action)),
            }
        };
        assert_eq!(request.calls.len(), 1, "unknown aliases do not execute");
        assert_eq!(request.calls[0].tool_id.as_ref(), call.tool_id());
        assert_eq!(request.calls[0].tool_name.as_str(), "Bash");
        assert_eq!(
            request.calls[0].builtin,
            Some(crate::BuiltinToolCallRuntime {
                spec,
                model: override_model
            })
        );
        let mut replayed =
            CoreAgentDrive::from_replayed(session_id, serde_json::from_slice(&checkpoint).unwrap());
        // Replaying the committed events needs no definitions, blobs, or codecs.
        replayed
            .resume_appended(
                events
                    .iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .unwrap();
        assert_eq!(replayed.state(), drive.state());
        let CoreAgentAction::InvokeTools { request: restored } =
            replayed.next_action(32, 64).unwrap()
        else {
            panic!("replayed invocation");
        };
        assert_eq!(restored, request);
        assert!(replayed.state().context.entries.iter().any(|entry| entry.content.content_ref == native_call && matches!(&entry.kind, ContextEntryKind::ToolCall { name, .. } if name.as_str() == "Bash")));
    }
    fn code_tool_fixture() -> (CoreAgentDrive, crate::WorkflowToolInvocationId) {
        let mut drive = CoreAgentDrive::from_replayed(
            SessionId::new("code-tool-session"),
            CoreAgentState::new(),
        );
        let declarations = [
            (
                "code_execute",
                crate::WorkflowToolCompletion::Joined {
                    reply_schema_ref: None,
                    deadline_after_ms: Some(60_000),
                },
            ),
            (
                "agent_run",
                crate::WorkflowToolCompletion::Joined {
                    reply_schema_ref: None,
                    deadline_after_ms: Some(60_000),
                },
            ),
            (
                "job_submit",
                crate::WorkflowToolCompletion::Promises {
                    reply_schema_ref: None,
                    deadline_after_ms: Some(60_000),
                    max_promises: 1,
                    key_source: crate::WorkflowToolCompletionKeySource::Reply,
                },
            ),
        ]
        .into_iter()
        .map(|(name, completion)| {
            crate::WorkflowToolDeclaration::new(
                WorkflowToolDefinition {
                    workflow_tool_id: crate::WorkflowToolId::new(name),
                    schema_revision: 1,
                    semantic_type: format!("test.{name}.v1"),
                    tool: test_tool_spec(name),
                },
                if name == "job_submit" {
                    crate::WorkflowToolTarget::Start {
                        start: crate::WorkflowStartRef {
                            recipe_format: 1,
                            recipe_revision: 1,
                            recipe_ref: BlobRef::from_bytes(b"recipe"),
                            recipe_fingerprint: "test-job-recipe".into(),
                        },
                    }
                } else {
                    crate::WorkflowToolTarget::Bound {
                        receiver: WorkflowEndpointRef {
                            workflow_id: format!("receiver-{name}"),
                            workflow_kind: "test.worker".into(),
                        },
                        dispatch: crate::BoundWorkflowToolDispatch::Push,
                    }
                },
                completion,
            )
        })
        .collect();
        let action = drive
            .admit_command(
                CoreAgentCommand::OpenDeclaredSession {
                    config: config(),
                    session_universe_id: uuid::Uuid::from_u128(7),
                    workflow_tools: crate::DeclaredSessionWorkflowTools::v1(None, declarations),
                },
                10,
            )
            .unwrap();
        commit_action(&mut drive, action);
        let tools = [
            "code_execute",
            "agent_run",
            "job_submit",
            "local_echo",
            "timer",
            "await",
        ]
        .into_iter()
        .map(test_tool_spec)
        .chain([runtime_inject_mcp_tool(
            "mcp_echo",
            crate::RemoteMcpApprovalPolicy::Never,
        )])
        .map(|tool| (tool.id.clone(), tool))
        .collect();
        let action = drive
            .admit_command(
                CoreAgentCommand::ReplaceTools {
                    expected_revision: None,
                    tools,
                },
                15,
            )
            .unwrap();
        commit_action(&mut drive, action);
        request_run(&mut drive, BlobRef::from_bytes(b"input"));
        let generation = drive_until_generate(&mut drive);
        let request = drive_until_tool_batch_request(&mut drive, generation, "code_execute");
        let (result, parent_id) = code_tool_workflow_effect(&request);
        let action = drive
            .resume_tool_batch(
                ToolInvocationBatchResult {
                    run_id: request.run_id,
                    turn_id: request.turn_id,
                    batch_id: request.batch_id,
                    results: vec![result],
                },
                90,
            )
            .unwrap();
        commit_action(&mut drive, action);
        (drive, parent_id)
    }

    fn code_tool_workflow_effect(
        request: &ToolInvocationBatchRequest,
    ) -> (ToolInvocationResult, crate::WorkflowToolInvocationId) {
        let call = &request.calls[0];
        let binding = &call.workflow_tool.as_ref().unwrap().binding;
        let invocation_id = crate::WorkflowToolInvocationId::for_call(
            binding.session_universe_id,
            &request.session_id,
            request.run_id,
            request.turn_id,
            request.batch_id,
            &call.call_id,
            &binding.binding_fingerprint,
        );
        let invocation = WorkflowToolInvocation {
            invocation_id: invocation_id.clone(),
            workflow_tool_id: binding.definition.workflow_tool_id.clone(),
            semantic_type: binding.definition.semantic_type.clone(),
            schema_revision: binding.definition.schema_revision,
            binding_fingerprint: binding.binding_fingerprint.clone(),
            session_universe_id: binding.session_universe_id,
            session_id: request.session_id.clone(),
            run_id: request.run_id,
            turn_id: request.turn_id,
            tool_batch_id: request.batch_id,
            tool_call_id: call.call_id.clone(),
            arguments_ref: call.arguments_ref.clone(),
            execution_context_ref: None,
            completion_promises: Some(BTreeMap::from([(
                crate::REPLY_COMPLETION_KEY.into(),
                PromiseId::from_number(request.promise_id_base),
            )])),
        };
        let mut result = completed_tool_result(request).results.remove(0);
        result.effects = vec![crate::with_completion_deadline(
            crate::workflow_tool_invoke_effect(&invocation),
            Some(60_090),
        )];
        (result, invocation_id)
    }

    fn code_tool_scope(
        parent_invocation_id: crate::WorkflowToolInvocationId,
    ) -> crate::CodeToolScopeSpec {
        crate::CodeToolScopeSpec {
            execution_id: "execution-1".into(),
            parent_invocation_id,
            bindings: ["agent_run", "job_submit", "local_echo", "timer", "await"]
                .into_iter()
                .map(|name| {
                    (
                        name.to_owned(),
                        crate::CodeToolBinding {
                            target: test_tool_id(name).into(),
                            tool_name: ToolName::new(name),
                        },
                    )
                })
                .collect(),
            max_calls: 16,
            max_in_flight: 8,
        }
    }

    fn code_tool_spec(request_id: &str, tool: &str) -> crate::CodeToolCallSpec {
        crate::CodeToolCallSpec {
            origin: crate::CodeToolOrigin {
                execution_id: "execution-1".into(),
                request_id: request_id.into(),
            },
            binding_id: tool.into(),
            tool_id: test_tool_id(tool),
            tool_name: ToolName::new(tool),
            arguments_ref: BlobRef::from_bytes(b"{}"),
        }
    }

    fn code_tool_commit(
        drive: &mut CoreAgentDrive,
        command: CoreAgentCommand,
    ) -> Vec<CoreAgentEntry> {
        let action = drive.admit_command(command, 100).unwrap();
        commit_action(drive, action)
    }

    #[test]
    fn code_tool_uses_the_remote_identity_from_its_pinned_scope() {
        let (mut drive, parent) = code_tool_fixture();
        let mut scope = code_tool_scope(parent);
        let mut call = code_tool_spec("1", "local_echo");
        call.tool_id = ToolId::new("mcp_echo");
        call.tool_name = ToolName::new("shortened_alias");
        scope.bindings.insert(
            call.binding_id.clone(),
            crate::CodeToolBinding {
                tool_name: call.tool_name.clone(),
                target: crate::ResolvedToolTarget::Mcp {
                    server_tool_id: call.tool_id.clone(),
                    server_label: "echo".into(),
                    remote_name: "hello".into(),
                },
            },
        );
        code_tool_commit(&mut drive, CoreAgentCommand::OpenCodeToolScope { scope });
        code_tool_commit(&mut drive, CoreAgentCommand::AdmitCodeToolCall { call });
        let request =
            crate::code_tool_request(drive.session_id(), drive.state(), "execution-1", "1")
                .unwrap();
        assert!(
            matches!(&request.calls[0].remote_mcp, Some(crate::RemoteMcpCallRuntime::Injected {remote_tool_name, ..}) if remote_tool_name == "hello")
        );
    }

    #[test]
    fn code_tool_parallel_calls_reserve_promises_deduplicate_and_replay_without_touching_outer_batch()
     {
        let (mut drive, parent) = code_tool_fixture();
        let mut replayed =
            CoreAgentDrive::from_replayed(drive.session_id().clone(), drive.state().clone());
        let outer = drive.state().runs.active.clone();
        let context = drive.state().context.clone();
        let mut log = code_tool_commit(
            &mut drive,
            CoreAgentCommand::OpenCodeToolScope {
                scope: code_tool_scope(parent),
            },
        );
        let first = code_tool_spec("1", "timer");
        let second = code_tool_spec("2", "local_echo");
        for call in [&first, &second] {
            log.extend(code_tool_commit(
                &mut drive,
                CoreAgentCommand::AdmitCodeToolCall { call: call.clone() },
            ));
        }
        let request =
            crate::code_tool_request(drive.session_id(), drive.state(), "execution-1", "1")
                .unwrap();
        let other = crate::code_tool_request(drive.session_id(), drive.state(), "execution-1", "2")
            .unwrap();
        assert_eq!(
            other.promise_id_base,
            request.promise_id_base + crate::CODE_TOOL_PROMISE_SLOTS
        );
        assert_ne!(other.calls[0].call_id, request.calls[0].call_id);
        assert!(matches!(
            drive
                .admit_command(
                    CoreAgentCommand::AdmitCodeToolCall {
                        call: first.clone()
                    },
                    100
                )
                .unwrap(),
            CoreAgentAction::Idle
        ));
        let mut conflict = first.clone();
        conflict.arguments_ref = BlobRef::from_bytes(b"different");
        assert!(matches!(
            drive.admit_command(CoreAgentCommand::AdmitCodeToolCall { call: conflict }, 100),
            Err(CoreAgentDriveError::Command(CommandError::Rejected(_)))
        ));
        let result = completed_tool_result(&other).results.remove(0);
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::CompleteCodeToolCall {
                origin: second.origin.clone(),
                result: result.clone(),
            },
        ));
        assert!(matches!(
            drive.admit_command(
                CoreAgentCommand::CompleteCodeToolCall {
                    origin: second.origin,
                    result
                },
                100
            ),
            Err(CoreAgentDriveError::Command(CommandError::Rejected(_)))
        ));
        let mut result =
            promise_tool_result(&request, &format!("promise_{}", request.promise_id_base))
                .results
                .remove(0);
        let mut overflowing = result.clone();
        overflowing.effects =
            promise_tool_result(&request, &format!("promise_{}", other.promise_id_base))
                .results
                .remove(0)
                .effects;
        assert!(
            drive
                .admit_command(
                    CoreAgentCommand::CompleteCodeToolCall {
                        origin: first.origin.clone(),
                        result: overflowing
                    },
                    100
                )
                .is_err()
        );
        result.model_visible_context_entries.clear();
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::CompleteCodeToolCall {
                origin: first.origin,
                result,
            },
        ));
        assert_eq!(drive.state().runs.active, outer);
        assert_eq!(drive.state().context, context);
        let retained =
            crate::storage::collect_blob_refs(&serde_json::to_value(drive.state()).unwrap());
        for call in drive.state().code_tools.scopes["execution-1"]
            .calls
            .values()
        {
            assert!(retained.contains(&call.spec.arguments_ref));
            if let crate::CodeToolCallStatus::Completed { result } = &call.status {
                for reference in result.output_ref.iter().chain(result.error_ref.iter()) {
                    assert!(retained.contains(reference));
                }
            }
        }
        assert!(
            drive
                .state()
                .promises
                .promises
                .contains_key(&PromiseId::from_number(request.promise_id_base))
        );
        replayed
            .resume_appended(
                log.iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .unwrap();
        assert_eq!(replayed.state(), drive.state());
    }

    #[test]
    fn code_tool_completion_stores_a_compact_result_and_replays() {
        let (mut drive, parent) = code_tool_fixture();
        let mut replayed =
            CoreAgentDrive::from_replayed(drive.session_id().clone(), drive.state().clone());
        let mut log = code_tool_commit(
            &mut drive,
            CoreAgentCommand::OpenCodeToolScope {
                scope: code_tool_scope(parent),
            },
        );
        let call = code_tool_spec("compact", "timer");
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::AdmitCodeToolCall { call: call.clone() },
        ));
        let request =
            crate::code_tool_request(drive.session_id(), drive.state(), "execution-1", "compact")
                .unwrap();
        let mut result =
            promise_tool_result(&request, &format!("promise_{}", request.promise_id_base))
                .results
                .remove(0);
        result.model_visible_context_entries[0].preview = Some("context".repeat(100_000));
        result.effects[0]
            .data
            .insert("diagnostic".into(), "effect".repeat(100_000));
        let attachment_ref = BlobRef::from_bytes(b"code tool attachment");
        result.attachments = vec![crate::Attachment::File(crate::FileAttachment::new(
            attachment_ref.clone(),
            "result.txt".into(),
            Some("text/plain".into()),
        ))];
        result.duration_ms = Some(21);
        result.output_bytes = Some(7_000);
        result.truncated = true;
        let completion = code_tool_commit(
            &mut drive,
            CoreAgentCommand::CompleteCodeToolCall {
                origin: call.origin.clone(),
                result: result.clone(),
            },
        );
        let stored = CoreAgentCodec.encode_entry(&completion[0]).unwrap();
        let durable = &stored.event.payload["code_tool"]["call_completed"]["result"];
        assert!(durable.is_object());
        assert!(durable.get("model_visible_context_entries").is_none());
        assert!(durable.get("effects").is_none());
        assert_eq!(durable["duration_ms"], 21);
        assert_eq!(durable["output_bytes"], 7_000);
        assert_eq!(durable["truncated"], true);
        assert!(serde_json::to_vec(&stored).unwrap().len() < 2_000);
        assert!(crate::storage::collect_blob_refs(durable).contains(&attachment_ref));
        assert!(completion.iter().any(|entry| matches!(
            &entry.event,
            CoreAgentEvent::Promise(PromiseEvent::Created { promise })
                if promise.promise_id == PromiseId::from_number(request.promise_id_base)
        )));
        log.extend(completion);
        let stored_log: Vec<_> = log
            .iter()
            .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
            .collect();
        replayed.resume_appended(stored_log).unwrap();
        assert_eq!(replayed.state(), drive.state());

        // Completing a call twice is refused: the host drops a result for a call
        // that is no longer pending before it reaches the reducer.
        assert!(matches!(
            drive.admit_command(
                CoreAgentCommand::CompleteCodeToolCall {
                    origin: call.origin,
                    result,
                },
                100,
            ),
            Err(CoreAgentDriveError::Command(CommandError::Rejected(_)))
        ));
    }

    #[test]
    fn code_tool_joined_and_submit_await_have_independent_waits_and_session_owned_results() {
        let (mut drive, parent) = code_tool_fixture();
        let outer = drive.state().runs.active.clone();
        let mut replayed =
            CoreAgentDrive::from_replayed(drive.session_id().clone(), drive.state().clone());
        let mut log = code_tool_commit(
            &mut drive,
            CoreAgentCommand::OpenCodeToolScope {
                scope: code_tool_scope(parent),
            },
        );
        let joined = code_tool_spec("joined", "agent_run");
        let submit = code_tool_spec("submit", "job_submit");
        let waiter = code_tool_spec("await", "await");
        for call in [&joined, &submit, &waiter] {
            log.extend(code_tool_commit(
                &mut drive,
                CoreAgentCommand::AdmitCodeToolCall { call: call.clone() },
            ));
        }
        let mut promises = Vec::new();
        for call in [&joined, &submit] {
            let request = crate::code_tool_request(
                drive.session_id(),
                drive.state(),
                "execution-1",
                &call.origin.request_id,
            )
            .unwrap();
            promises.push(PromiseId::from_number(request.promise_id_base));
            let (result, invocation) = code_tool_workflow_effect(&request);
            let repeated_result = result.clone();
            log.extend(code_tool_commit(
                &mut drive,
                CoreAgentCommand::CompleteCodeToolCall {
                    origin: call.origin.clone(),
                    result,
                },
            ));
            assert!(
                drive
                    .state()
                    .workflow_tools
                    .bound_invocations
                    .contains_key(&invocation)
                    || drive
                        .state()
                        .workflow_tools
                        .start_requests
                        .contains_key(&invocation)
            );
            // A joined call is now waiting and a submit call is complete: neither
            // takes a second result.
            assert!(matches!(
                drive.admit_command(
                    CoreAgentCommand::CompleteCodeToolCall {
                        origin: call.origin.clone(),
                        result: repeated_result
                    },
                    100
                ),
                Err(CoreAgentDriveError::Command(CommandError::Rejected(_)))
            ));
        }
        assert!(matches!(
            crate::code_tool_call(drive.state(), &joined.origin)
                .unwrap()
                .status,
            crate::CodeToolCallStatus::Waiting { .. }
        ));
        assert!(
            crate::code_tool_call(drive.state(), &submit.origin)
                .unwrap()
                .status
                .is_terminal()
        );
        let forbidden = CoreAgentCommand::DeferCodeToolCall {
            origin: waiter.origin.clone(),
            spec: AwaitSpec {
                promise_ids: vec![promises[0].clone()],
                mode: AwaitMode::All,
                deadline_at_ms: None,
            },
        };
        assert!(drive.admit_command(forbidden, 100).is_err());
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::DeferCodeToolCall {
                origin: waiter.origin.clone(),
                spec: AwaitSpec {
                    promise_ids: vec![promises[1].clone()],
                    mode: AwaitMode::All,
                    deadline_at_ms: None,
                },
            },
        ));
        assert_eq!(
            crate::code_tool_wake(drive.state(), &joined.origin, 100),
            None
        );
        assert_eq!(
            crate::code_tool_wake(drive.state(), &waiter.origin, 100),
            None
        );
        for promise_id in &promises {
            log.extend(code_tool_commit(
                &mut drive,
                CoreAgentCommand::ResolvePromise {
                    promise_id: promise_id.clone(),
                    resolution: crate::PromiseResolution::Resolved {
                        payload_ref: Some(BlobRef::from_bytes(promise_id.as_str().as_bytes())),
                    },
                },
            ));
        }
        let result = crate::code_tool_joined_result(drive.state(), &joined.origin, false).unwrap();
        let mut wrong = result.clone();
        wrong.output_ref = Some(BlobRef::from_bytes(b"wrong"));
        assert!(
            drive
                .admit_command(
                    CoreAgentCommand::ResumeCodeToolCall {
                        origin: joined.origin.clone(),
                        result: wrong,
                        claim_observed_at_ms: 100
                    },
                    100
                )
                .is_err()
        );
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::ResumeCodeToolCall {
                origin: joined.origin.clone(),
                result: result.clone(),
                claim_observed_at_ms: 100,
            },
        ));
        assert!(matches!(
            drive.admit_command(
                CoreAgentCommand::ResumeCodeToolCall {
                    origin: joined.origin,
                    result,
                    claim_observed_at_ms: 100,
                },
                100,
            ),
            Err(CoreAgentDriveError::Command(CommandError::Rejected(_)))
        ));
        let call_id = crate::code_tool_call(drive.state(), &waiter.origin)
            .unwrap()
            .call_id
            .clone();
        let result = ToolInvocationResult {
            call_id,
            status: ToolCallStatus::Succeeded,
            output_ref: Some(BlobRef::from_bytes(b"await projection")),
            error_ref: None,
            model_visible_context_entries: Vec::new(),
            effects: Vec::new(),
            attachments: Vec::new(),
            duration_ms: None,
            output_bytes: None,
            truncated: false,
        };
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::ResumeCodeToolCall {
                origin: waiter.origin,
                result,
                claim_observed_at_ms: 100,
            },
        ));
        assert_eq!(drive.state().runs.active, outer);
        replayed
            .resume_appended(
                log.iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .unwrap();
        assert_eq!(replayed.state(), drive.state());
    }

    #[test]
    fn code_tool_scope_closure_preserves_completed_effects_and_cancels_only_owned_joined_waits() {
        let (mut drive, parent) = code_tool_fixture();
        code_tool_commit(
            &mut drive,
            CoreAgentCommand::OpenCodeToolScope {
                scope: code_tool_scope(parent),
            },
        );
        let joined = code_tool_spec("joined", "agent_run");
        let submit = code_tool_spec("submit", "job_submit");
        for call in [&joined, &submit] {
            code_tool_commit(
                &mut drive,
                CoreAgentCommand::AdmitCodeToolCall { call: call.clone() },
            );
            let request = crate::code_tool_request(
                drive.session_id(),
                drive.state(),
                "execution-1",
                &call.origin.request_id,
            )
            .unwrap();
            let (result, _) = code_tool_workflow_effect(&request);
            code_tool_commit(
                &mut drive,
                CoreAgentCommand::CompleteCodeToolCall {
                    origin: call.origin.clone(),
                    result,
                },
            );
        }
        let submit_outcome = crate::code_tool_call(drive.state(), &submit.origin)
            .unwrap()
            .clone();
        code_tool_commit(
            &mut drive,
            CoreAgentCommand::CloseCodeToolScope {
                execution_id: "execution-1".into(),
            },
        );
        assert!(
            drive
                .admit_command(
                    CoreAgentCommand::AdmitCodeToolCall {
                        call: code_tool_spec("late", "local_echo")
                    },
                    100
                )
                .is_err()
        );
        assert_eq!(
            crate::code_tool_wake(drive.state(), &joined.origin, 100),
            Some(AwaitOutcome::Cancelled)
        );
        let result = crate::code_tool_joined_result(drive.state(), &joined.origin, true).unwrap();
        assert_eq!(result.status, ToolCallStatus::Cancelled);
        // The closing scope cancelled the promise, not the receiver.
        assert_eq!(result.error_ref, Some(crate::cancelled_tool_result_ref()));
        code_tool_commit(
            &mut drive,
            CoreAgentCommand::ResumeCodeToolCall {
                origin: joined.origin,
                result,
                claim_observed_at_ms: 100,
            },
        );
        assert_eq!(
            crate::code_tool_call(drive.state(), &submit.origin),
            Some(&submit_outcome)
        );
        assert_eq!(
            drive.state().promises.promises
                [&PromiseId::from_number(submit_outcome.promise_id_base)]
                .status,
            PromiseStatus::Pending
        );
        assert!(
            drive
                .state()
                .runs
                .active
                .as_ref()
                .unwrap()
                .parked_tool_batch
                .is_some()
        );
    }

    #[test]
    fn recorded_code_tool_scope_and_calls_replay_past_todays_limits() {
        let (mut drive, parent) = code_tool_fixture();
        let mut scope = code_tool_scope(parent);
        scope.max_calls = crate::MAX_CODE_TOOL_CALLS_PER_SCOPE + 1;
        assert!(
            drive
                .admit_command(
                    CoreAgentCommand::OpenCodeToolScope {
                        scope: scope.clone()
                    },
                    100
                )
                .is_err(),
            "admission still bounds the scope"
        );
        recorded(
            &mut drive,
            CoreAgentEvent::CodeTool(crate::CodeToolEvent::ScopeOpened { scope }),
        )
        .expect("a recorded scope is a fact");

        // A lowered in-flight limit must not refuse calls that were admitted.
        drive
            .state
            .code_tools
            .scopes
            .get_mut("execution-1")
            .unwrap()
            .spec
            .max_in_flight = 1;
        for request_id in ["1", "2"] {
            let promise_id_base = drive.state().id_cursors.last_promise_id + 1;
            recorded(
                &mut drive,
                CoreAgentEvent::CodeTool(crate::CodeToolEvent::CallAdmitted {
                    call: code_tool_spec(request_id, "local_echo"),
                    promise_id_base,
                }),
            )
            .expect("a recorded call is a fact");
        }

        let mut ungranted = code_tool_spec("3", "local_echo");
        ungranted.binding_id = "not-granted".into();
        let promise_id_base = drive.state().id_cursors.last_promise_id + 1;
        recorded(
            &mut drive,
            CoreAgentEvent::CodeTool(crate::CodeToolEvent::CallAdmitted {
                call: ungranted,
                promise_id_base,
            }),
        )
        .expect_err("a call must still name a binding its scope granted");
    }

    #[test]
    fn code_tool_admission_enforces_binding_limits_staleness_and_parent_authority() {
        let (mut drive, parent) = code_tool_fixture();
        let mut scope = code_tool_scope(parent);
        scope.max_calls = 1;
        scope.max_in_flight = 1;
        let mut invalid = scope.clone();
        invalid.parent_invocation_id =
            crate::WorkflowToolInvocationId::new(format!("wti:sha256:{}", "f".repeat(64)));
        assert!(
            drive
                .admit_command(CoreAgentCommand::OpenCodeToolScope { scope: invalid }, 100)
                .is_err()
        );
        let mut recursive = scope.clone();
        recursive.bindings.insert(
            "code_execute".into(),
            crate::CodeToolBinding {
                target: ToolId::new("code_execute").into(),
                tool_name: ToolName::new("code_execute"),
            },
        );
        assert!(
            drive
                .admit_command(
                    CoreAgentCommand::OpenCodeToolScope { scope: recursive },
                    100
                )
                .is_err()
        );
        code_tool_commit(&mut drive, CoreAgentCommand::OpenCodeToolScope { scope });
        let mut forged = code_tool_spec("1", "local_echo");
        forged.tool_name = ToolName::new("Bash");
        assert!(
            drive
                .admit_command(CoreAgentCommand::AdmitCodeToolCall { call: forged }, 100)
                .is_err()
        );
        code_tool_commit(
            &mut drive,
            CoreAgentCommand::AdmitCodeToolCall {
                call: code_tool_spec("1", "local_echo"),
            },
        );
        assert!(
            drive
                .admit_command(
                    CoreAgentCommand::AdmitCodeToolCall {
                        call: code_tool_spec("2", "local_echo")
                    },
                    100
                )
                .is_err()
        );
        // The parent batch is open, so the catalog this scope was granted from
        // cannot go stale underneath it.
        let tools = drive.state().tooling.tools.clone();
        assert!(matches!(
            drive.admit_command(
                CoreAgentCommand::ReplaceTools {
                    expected_revision: None,
                    tools,
                },
                100,
            ),
            Err(CoreAgentDriveError::Command(CommandError::Rejected(rejection)))
                if rejection.kind == CommandRejectionKind::ActiveWork
        ));
        crate::code_tool_request(drive.session_id(), drive.state(), "execution-1", "1")
            .expect("the scope stays usable");
    }

    #[test]
    fn every_code_tool_lifecycle_event_is_attributed_to_its_parent_call() {
        let (mut drive, parent) = code_tool_fixture();
        let checkpoint = drive.state().clone();
        let mut log = code_tool_commit(
            &mut drive,
            CoreAgentCommand::OpenCodeToolScope {
                scope: code_tool_scope(parent),
            },
        );
        let joined = code_tool_spec("joined", "agent_run");
        let submit = code_tool_spec("submit", "job_submit");
        let waiter = code_tool_spec("await", "await");
        for call in [&joined, &submit, &waiter] {
            log.extend(code_tool_commit(
                &mut drive,
                CoreAgentCommand::AdmitCodeToolCall { call: call.clone() },
            ));
        }
        let mut submitted = None;
        for call in [&joined, &submit] {
            let request = crate::code_tool_request(
                drive.session_id(),
                drive.state(),
                "execution-1",
                &call.origin.request_id,
            )
            .unwrap();
            submitted = Some(PromiseId::from_number(request.promise_id_base));
            let (result, _) = code_tool_workflow_effect(&request);
            log.extend(code_tool_commit(
                &mut drive,
                CoreAgentCommand::CompleteCodeToolCall {
                    origin: call.origin.clone(),
                    result,
                },
            ));
        }
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::DeferCodeToolCall {
                origin: waiter.origin.clone(),
                spec: AwaitSpec {
                    promise_ids: vec![submitted.unwrap()],
                    mode: AwaitMode::All,
                    deadline_at_ms: None,
                },
            },
        ));
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::CloseCodeToolScope {
                execution_id: "execution-1".into(),
            },
        ));

        let outer = checkpoint.runs.active.as_ref().unwrap();
        let run_id = outer.run_id;
        let mut seen = std::collections::BTreeSet::new();
        for entry in &log {
            let CoreAgentEvent::CodeTool(event) = &entry.event else {
                continue;
            };
            assert_eq!(entry.joins.run_id, Some(run_id), "{event:?}");
            assert!(entry.joins.turn_id.is_some(), "{event:?}");
            assert!(entry.joins.tool_batch_id.is_some(), "{event:?}");
            let (name, call_id) = match event {
                crate::CodeToolEvent::ScopeOpened { .. } => ("opened", None),
                crate::CodeToolEvent::ScopeClosed { .. } => ("closed", None),
                crate::CodeToolEvent::CallAdmitted { call, .. } => {
                    ("admitted", Some(crate::code_tool_call_id(&call.origin)))
                }
                crate::CodeToolEvent::CallCompleted { origin, .. } => {
                    ("completed", Some(crate::code_tool_call_id(origin)))
                }
                crate::CodeToolEvent::CallDeferred { origin, suspension } => (
                    match suspension {
                        ToolBatchSuspension::JoinedWorkflowCalls { .. } => "deferred joined",
                        _ => "deferred await",
                    },
                    Some(crate::code_tool_call_id(origin)),
                ),
            };
            assert_eq!(entry.joins.tool_call_id, call_id, "{name}");
            seen.insert(name);
        }
        assert_eq!(
            seen.into_iter().collect::<Vec<_>>(),
            vec![
                "admitted",
                "closed",
                "completed",
                "deferred await",
                "deferred joined",
                "opened"
            ]
        );

        // Joins sit beside the events and change nothing about what the state becomes.
        let mut replayed = checkpoint;
        for entry in &log {
            crate::apply_event(&mut replayed, entry).unwrap();
        }
        assert_eq!(&replayed, drive.state());
    }

    #[test]
    fn code_tool_start_failure_reuses_promise_failure_and_a_full_tool_refuses_until_one_settles() {
        let (mut drive, parent) = code_tool_fixture();
        let mut scope = code_tool_scope(parent);
        scope.max_calls = 64;
        scope.max_in_flight = 64;
        code_tool_commit(&mut drive, CoreAgentCommand::OpenCodeToolScope { scope });
        let submit = code_tool_spec("submit", "job_submit");
        code_tool_commit(
            &mut drive,
            CoreAgentCommand::AdmitCodeToolCall {
                call: submit.clone(),
            },
        );
        let request =
            crate::code_tool_request(drive.session_id(), drive.state(), "execution-1", "submit")
                .unwrap();
        let (result, invocation_id) = code_tool_workflow_effect(&request);
        code_tool_commit(
            &mut drive,
            CoreAgentCommand::CompleteCodeToolCall {
                origin: submit.origin.clone(),
                result,
            },
        );
        let outcome = crate::code_tool_call(drive.state(), &submit.origin)
            .unwrap()
            .clone();
        let error_ref = BlobRef::from_bytes(b"start denied");
        code_tool_commit(
            &mut drive,
            CoreAgentCommand::FailWorkflowToolStart {
                invocation_id,
                error_ref: error_ref.clone(),
            },
        );
        let promise =
            &drive.state().promises.promises[&PromiseId::from_number(request.promise_id_base)];
        assert_eq!(promise.status, PromiseStatus::Failed);
        assert_eq!(promise.error_ref, Some(error_ref));
        assert_eq!(
            crate::code_tool_call(drive.state(), &submit.origin),
            Some(&outcome)
        );
        let admit_joined = |drive: &mut CoreAgentDrive, index: u32| {
            let call = code_tool_spec(&format!("joined-{index}"), "agent_run");
            code_tool_commit(
                drive,
                CoreAgentCommand::AdmitCodeToolCall { call: call.clone() },
            );
            let request = crate::code_tool_request(
                drive.session_id(),
                drive.state(),
                "execution-1",
                &call.origin.request_id,
            )
            .unwrap();
            let promise_id = PromiseId::from_number(request.promise_id_base);
            (
                call.origin,
                code_tool_workflow_effect(&request).0,
                promise_id,
            )
        };
        let mut first_promise = None;
        for index in 0..crate::MAX_IN_FLIGHT_WORKFLOW_TOOL_INVOCATIONS {
            let (origin, result, promise_id) = admit_joined(&mut drive, index);
            first_promise.get_or_insert(promise_id);
            code_tool_commit(
                &mut drive,
                CoreAgentCommand::CompleteCodeToolCall { origin, result },
            );
        }
        // The call itself is admitted. Its invocation is what the limit refuses, and
        // that fails the one call.
        let (origin, result, _) =
            admit_joined(&mut drive, crate::MAX_IN_FLIGHT_WORKFLOW_TOOL_INVOCATIONS);
        let refused = CoreAgentCommand::CompleteCodeToolCall { origin, result };
        let error = drive
            .admit_command(refused.clone(), 100)
            .expect_err("the tool is at its limit");
        assert!(
            error
                .to_string()
                .contains(&crate::in_flight_limit_message(&WorkflowToolId::new(
                    "agent_run"
                ))),
            "{error}"
        );
        code_tool_commit(
            &mut drive,
            CoreAgentCommand::ResolvePromise {
                promise_id: first_promise.unwrap(),
                resolution: crate::PromiseResolution::Resolved { payload_ref: None },
            },
        );
        code_tool_commit(&mut drive, refused);
    }
    #[test]
    fn code_tool_cancellation_drains_late_effects_before_outer_batch_and_run_finish() {
        let (mut drive, parent) = code_tool_fixture();
        code_tool_commit(
            &mut drive,
            CoreAgentCommand::OpenCodeToolScope {
                scope: code_tool_scope(parent),
            },
        );
        let joined = code_tool_spec("joined", "agent_run");
        let ordinary = code_tool_spec("ordinary", "timer");
        for call in [&joined, &ordinary] {
            code_tool_commit(
                &mut drive,
                CoreAgentCommand::AdmitCodeToolCall { call: call.clone() },
            );
        }
        let joined_request =
            crate::code_tool_request(drive.session_id(), drive.state(), "execution-1", "joined")
                .unwrap();
        let ordinary_request =
            crate::code_tool_request(drive.session_id(), drive.state(), "execution-1", "ordinary")
                .unwrap();
        let (joined_effect, _) = code_tool_workflow_effect(&joined_request);
        code_tool_commit(
            &mut drive,
            CoreAgentCommand::CompleteCodeToolCall {
                origin: joined.origin.clone(),
                result: joined_effect,
            },
        );
        let mut replayed =
            CoreAgentDrive::from_replayed(drive.session_id().clone(), drive.state().clone());
        assert!(
            drive
                .admit_command(CoreAgentCommand::CloseSession { force: false }, 100)
                .is_err()
        );
        let mut log = code_tool_commit(
            &mut drive,
            CoreAgentCommand::CancelRun {
                run_id: ordinary_request.run_id,
                requested_by: None,
            },
        );
        assert!(!crate::code_tool_scope_is_live(
            drive.state(),
            &drive.state().code_tools.scopes["execution-1"].spec
        ));
        assert!(matches!(
            drive.next_action(100, 64).unwrap(),
            CoreAgentAction::Idle
        ));
        let outer_unpark = CoreAgentCommand::UnparkToolBatch(UnparkToolBatchCommand {
            run_id: ordinary_request.run_id,
            batch_id: ordinary_request.batch_id,
            claim: AwaitOutcome::Cancelled,
            claim_observed_at_ms: 100,
            output: ToolBatchUnparkOutput::JoinedWorkflowCalls {
                additional_context: Vec::new(),
            },
        });
        assert!(drive.admit_command(outer_unpark.clone(), 100).is_err());
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::CloseCodeToolScope {
                execution_id: "execution-1".into(),
            },
        ));
        let result = promise_tool_result(
            &ordinary_request,
            &format!("promise_{}", ordinary_request.promise_id_base),
        )
        .results
        .remove(0);
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::CompleteCodeToolCall {
                origin: ordinary.origin.clone(),
                result,
            },
        ));
        assert_eq!(
            drive.state().promises.promises
                [&PromiseId::from_number(ordinary_request.promise_id_base)]
                .status,
            PromiseStatus::Pending
        );
        let result = crate::code_tool_joined_result(drive.state(), &joined.origin, true).unwrap();
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::ResumeCodeToolCall {
                origin: joined.origin,
                result,
                claim_observed_at_ms: 100,
            },
        ));
        assert!(
            matches!(&crate::code_tool_call(drive.state(), &ordinary.origin).unwrap().status, crate::CodeToolCallStatus::Completed { result } if result.status == ToolCallStatus::Succeeded)
        );
        log.extend(code_tool_commit(&mut drive, outer_unpark));
        for _ in 0..8 {
            let action = drive.next_action(100, 64).unwrap();
            if matches!(action, CoreAgentAction::Idle) {
                break;
            }
            log.extend(commit_action(&mut drive, action));
        }
        assert!(drive.state().runs.active.is_none());
        assert_eq!(
            drive.state().runs.finished.last().unwrap().status,
            RunStatus::Cancelled
        );
        // The closed scope left state with its finished parent; the log keeps it.
        assert!(drive.state().code_tools.scopes.is_empty());
        assert_eq!(
            drive.state().promises.promises
                [&PromiseId::from_number(ordinary_request.promise_id_base)]
                .status,
            PromiseStatus::Cancelled
        );
        log.extend(code_tool_commit(
            &mut drive,
            CoreAgentCommand::CloseSession { force: false },
        ));
        replayed
            .resume_appended(
                log.iter()
                    .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                    .collect(),
            )
            .unwrap();
        assert_eq!(replayed.state(), drive.state());
    }
    #[test]
    fn code_tool_force_recovery_records_unknown_unfinished_outcomes_and_replays() {
        for close_session in [false, true] {
            let (mut drive, parent) = code_tool_fixture();
            code_tool_commit(
                &mut drive,
                CoreAgentCommand::OpenCodeToolScope {
                    scope: code_tool_scope(parent),
                },
            );
            let pending = code_tool_spec("pending", "local_echo");
            let joined = code_tool_spec("joined", "agent_run");
            let finished = code_tool_spec("finished", "local_echo");
            for call in [&pending, &joined, &finished] {
                code_tool_commit(
                    &mut drive,
                    CoreAgentCommand::AdmitCodeToolCall { call: call.clone() },
                );
            }
            let request = crate::code_tool_request(
                drive.session_id(),
                drive.state(),
                "execution-1",
                "joined",
            )
            .unwrap();
            let (result, _) = code_tool_workflow_effect(&request);
            code_tool_commit(
                &mut drive,
                CoreAgentCommand::CompleteCodeToolCall {
                    origin: joined.origin.clone(),
                    result,
                },
            );
            let request = crate::code_tool_request(
                drive.session_id(),
                drive.state(),
                "execution-1",
                "finished",
            )
            .unwrap();
            let result = completed_tool_result(&request).results.remove(0);
            code_tool_commit(
                &mut drive,
                CoreAgentCommand::CompleteCodeToolCall {
                    origin: finished.origin.clone(),
                    result,
                },
            );
            let finished_outcome = crate::code_tool_call(drive.state(), &finished.origin)
                .unwrap()
                .clone();
            let request = crate::code_tool_request(
                drive.session_id(),
                drive.state(),
                "execution-1",
                "pending",
            )
            .unwrap();
            let late_result = completed_tool_result(&request).results.remove(0);
            let mut replayed =
                CoreAgentDrive::from_replayed(drive.session_id().clone(), drive.state().clone());
            let command = if close_session {
                CoreAgentCommand::CloseSession { force: true }
            } else {
                CoreAgentCommand::ForceCancelRun {
                    run_id: request.run_id,
                }
            };
            let log = code_tool_commit(&mut drive, command);
            assert!(drive.state().runs.active.is_none());
            let scope = &drive.state().code_tools.scopes["execution-1"];
            assert!(scope.closed);
            for origin in [&pending.origin, &joined.origin] {
                let crate::CodeToolCallStatus::Completed { result } =
                    &crate::code_tool_call(drive.state(), origin).unwrap().status
                else {
                    panic!("forced interruption must terminate Update waiters");
                };
                assert_eq!(result.status, ToolCallStatus::Unavailable);
                assert_eq!(result.error_ref, Some(crate::code_tool_interrupted_ref()));
            }
            assert_eq!(
                crate::code_tool_call(drive.state(), &finished.origin),
                Some(&finished_outcome)
            );
            assert!(
                drive
                    .admit_command(
                        CoreAgentCommand::CompleteCodeToolCall {
                            origin: pending.origin,
                            result: late_result
                        },
                        100
                    )
                    .is_err()
            );
            if close_session {
                assert_eq!(drive.state().lifecycle.status, CoreAgentStatus::Closed);
            }
            replayed
                .resume_appended(
                    log.iter()
                        .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                        .collect(),
                )
                .unwrap();
            assert_eq!(replayed.state(), drive.state());
        }
    }
    #[test]
    fn code_tool_close_before_joined_preparation_cancels_late_pending_reply_and_replays() {
        for resolve_before_resume in [false, true] {
            let (mut drive, parent) = code_tool_fixture();
            code_tool_commit(
                &mut drive,
                CoreAgentCommand::OpenCodeToolScope {
                    scope: code_tool_scope(parent),
                },
            );
            let joined = code_tool_spec("joined", "agent_run");
            let submitted = code_tool_spec("submitted", "job_submit");
            for call in [&joined, &submitted] {
                code_tool_commit(
                    &mut drive,
                    CoreAgentCommand::AdmitCodeToolCall { call: call.clone() },
                );
            }
            let joined_request = crate::code_tool_request(
                drive.session_id(),
                drive.state(),
                "execution-1",
                "joined",
            )
            .unwrap();
            let submit_request = crate::code_tool_request(
                drive.session_id(),
                drive.state(),
                "execution-1",
                "submitted",
            )
            .unwrap();
            let reply_id = PromiseId::from_number(joined_request.promise_id_base);
            let submitted_id = PromiseId::from_number(submit_request.promise_id_base);
            let mut replayed =
                CoreAgentDrive::from_replayed(drive.session_id().clone(), drive.state().clone());
            let mut log = code_tool_commit(
                &mut drive,
                CoreAgentCommand::CloseCodeToolScope {
                    execution_id: "execution-1".into(),
                },
            );
            assert!(!drive.state().promises.promises.contains_key(&reply_id));
            for (call, request) in [(&joined, &joined_request), (&submitted, &submit_request)] {
                let (result, _) = code_tool_workflow_effect(request);
                log.extend(code_tool_commit(
                    &mut drive,
                    CoreAgentCommand::CompleteCodeToolCall {
                        origin: call.origin.clone(),
                        result,
                    },
                ));
            }
            assert_eq!(
                drive.state().promises.promises[&reply_id].status,
                PromiseStatus::Pending
            );
            if resolve_before_resume {
                log.extend(code_tool_commit(
                    &mut drive,
                    CoreAgentCommand::ResolvePromise {
                        promise_id: reply_id.clone(),
                        resolution: crate::PromiseResolution::Resolved {
                            payload_ref: Some(BlobRef::from_bytes(b"already committed")),
                        },
                    },
                ));
            }
            let result =
                crate::code_tool_joined_result(drive.state(), &joined.origin, true).unwrap();
            assert_eq!(
                result.status,
                if resolve_before_resume {
                    ToolCallStatus::Succeeded
                } else {
                    ToolCallStatus::Cancelled
                }
            );
            let resumed = code_tool_commit(
                &mut drive,
                CoreAgentCommand::ResumeCodeToolCall {
                    origin: joined.origin,
                    result,
                    claim_observed_at_ms: 100,
                },
            );
            assert_eq!(resumed.iter().filter(|entry| matches!(&entry.event, CoreAgentEvent::Promise(PromiseEvent::Cancelled { promise_id }) if promise_id == &reply_id)).count(), usize::from(!resolve_before_resume));
            log.extend(resumed);
            assert_eq!(
                drive.state().promises.promises[&reply_id].status,
                if resolve_before_resume {
                    PromiseStatus::Resolved
                } else {
                    PromiseStatus::Cancelled
                }
            );
            assert_eq!(
                drive.state().promises.promises[&submitted_id].status,
                PromiseStatus::Pending
            );
            assert!(
                matches!(&crate::code_tool_call(drive.state(), &submitted.origin).unwrap().status, crate::CodeToolCallStatus::Completed { result } if result.status == ToolCallStatus::Succeeded)
            );
            replayed
                .resume_appended(
                    log.iter()
                        .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                        .collect(),
                )
                .unwrap();
            assert_eq!(replayed.state(), drive.state());
        }
    }

    fn rejection_of(error: CoreAgentDriveError) -> crate::CommandRejection {
        match error {
            CoreAgentDriveError::Command(CommandError::Rejected(rejection)) => rejection,
            other => panic!("expected a command rejection, got {other:?}"),
        }
    }

    #[test]
    fn caller_input_is_invalid_and_reads_without_reducer_vocabulary() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session_1"), CoreAgentState::new());
        open_session(&mut drive);
        let run_config = RunConfig {
            tool_choice: Some(ToolChoice::Specific {
                tool_id: ToolId::new("typo"),
            }),
            ..RunConfig::default()
        };
        let rejection = rejection_of(
            drive
                .admit_command(
                    request_run_command(None, user_input(BlobRef::from_bytes(b"x")), run_config),
                    20,
                )
                .expect_err("dangling tool choice"),
        );
        assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
        assert_eq!(
            rejection.to_string(),
            "tool_choice references missing active tool typo"
        );
    }

    #[test]
    fn every_stale_expected_revision_is_a_revision_conflict() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session_1"), CoreAgentState::new());
        open_session(&mut drive);
        for command in [
            CoreAgentCommand::ReplaceSessionConfig {
                expected_revision: Some(99),
                config: config(),
            },
            CoreAgentCommand::ReplaceTools {
                expected_revision: Some(99),
                tools: Default::default(),
            },
            CoreAgentCommand::RemoveContext {
                expected_revision: Some(99),
                key: ContextEntryKey::new("notes"),
            },
        ] {
            let rejection = rejection_of(drive.admit_command(command, 20).expect_err("stale"));
            assert_eq!(rejection.kind, CommandRejectionKind::RevisionConflict);
        }
    }

    #[test]
    fn a_session_that_is_not_open_refuses_by_lifecycle() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session_1"), CoreAgentState::new());
        let rejection = rejection_of(
            drive
                .admit_command(CoreAgentCommand::CompactContext, 20)
                .expect_err("not open"),
        );
        assert_eq!(rejection.kind, CommandRejectionKind::SessionLifecycle);
        assert_eq!(rejection.to_string(), "session must be open");
    }

    #[test]
    fn manual_compaction_refusals_are_about_state_and_not_input() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session_1"), CoreAgentState::new());
        open_session(&mut drive);
        let rejection = rejection_of(
            drive
                .admit_command(CoreAgentCommand::CompactContext, 20)
                .expect_err("nothing to compact"),
        );
        assert_eq!(rejection.kind, CommandRejectionKind::Refused);
    }

    /// A drive that keeps its log, for tests that end by replaying it.
    struct LoggedDrive {
        drive: CoreAgentDrive,
        log: Vec<CoreAgentEntry>,
    }

    impl LoggedDrive {
        fn open(config: SessionConfig, tools: &[&str]) -> Self {
            let mut logged = Self {
                drive: CoreAgentDrive::from_replayed(
                    SessionId::new("session-logged"),
                    CoreAgentState::new(),
                ),
                log: Vec::new(),
            };
            logged.admit(CoreAgentCommand::OpenSession { config });
            if !tools.is_empty() {
                let tools = tools
                    .iter()
                    .map(|name| {
                        let spec = test_tool_spec(name);
                        (spec.id.clone(), spec)
                    })
                    .collect();
                logged.admit(CoreAgentCommand::ReplaceTools {
                    expected_revision: None,
                    tools,
                });
            }
            logged
        }

        fn commit(&mut self, action: CoreAgentAction) -> Vec<CoreAgentEntry> {
            let entries = commit_action(&mut self.drive, action);
            self.log.extend(entries.clone());
            entries
        }

        fn admit(&mut self, command: CoreAgentCommand) -> Vec<CoreAgentEntry> {
            let action = self.drive.admit_command(command, 50).expect("admit");
            self.commit(action)
        }

        fn request_run(&mut self, text: &[u8]) {
            self.admit(request_run_command(
                None,
                user_input(BlobRef::from_bytes(text)),
                run_config(),
            ));
        }

        /// Commit planned appends until the drive asks for something else.
        fn pump(&mut self) -> CoreAgentAction {
            loop {
                match self.drive.next_action_unbounded(60).expect("next action") {
                    action @ CoreAgentAction::AppendEvents { .. } => {
                        self.commit(action);
                    }
                    action => return action,
                }
            }
        }

        fn until_generate(&mut self) -> LlmGenerationRequest {
            match self.pump() {
                CoreAgentAction::GenerateLlm { request } => request,
                other => panic!("expected a generation, got {other:?}"),
            }
        }

        fn until_tools(&mut self) -> ToolInvocationBatchRequest {
            match self.pump() {
                CoreAgentAction::InvokeTools { request } => request,
                other => panic!("expected a tool batch, got {other:?}"),
            }
        }

        fn resume(&mut self, result: LlmGenerationResult) {
            let action = self.drive.resume_generation(result, 70).expect("resume");
            self.commit(action);
        }

        fn steer(&mut self, run_id: RunId, text: &[u8]) {
            self.admit(CoreAgentCommand::RequestRunSteering {
                submission_id: crate::SubmissionId::new(format!("steer-{}", self.log.len())),
                run_id,
                input: user_input(BlobRef::from_bytes(text)),
                requested_by: None,
            });
        }

        fn last_run(&self) -> &crate::RunRecord {
            self.drive
                .state()
                .runs
                .finished
                .last()
                .expect("a finished run")
        }

        /// A fresh reduction of the log reaches the same state, and that state
        /// plans the same next step.
        fn assert_replays(&self, seed: impl FnOnce(&mut CoreAgentDrive)) {
            let mut replayed = CoreAgentDrive::from_replayed(
                self.drive.session_id().clone(),
                CoreAgentState::new(),
            );
            seed(&mut replayed);
            replayed
                .resume_appended(
                    self.log
                        .iter()
                        .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
                        .collect(),
                )
                .expect("the log replays");
            assert_eq!(replayed.state(), self.drive.state());
        }
    }

    mod detached;
    mod queued_steering;

    fn tool_call_input(call: &ObservedToolCall) -> ContextEntryInput {
        ContextEntryInput {
            kind: ContextEntryKind::ToolCall {
                call_id: call.call_id.clone(),
                name: call.tool_name.clone(),
            },
            content: crate::ContentRef {
                content_ref: BlobRef::from_bytes(call.call_id.as_str().as_bytes()),
                media_type: None,
                provider_kind: None,
            },
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        }
    }

    fn generation_result(
        request: &LlmGenerationRequest,
        status: LlmGenerationStatus,
        finish: LlmFinish,
        context_entries: Vec<ContextEntryInput>,
        tool_calls: Vec<ObservedToolCall>,
    ) -> LlmGenerationResult {
        LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries,
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: None,
                finish,
                usage: None,
                tool_calls,
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        }
    }

    /// A successful turn that calls these tools, with their call entries.
    fn tool_call_turn(
        request: &LlmGenerationRequest,
        finish: LlmFinish,
        calls: Vec<ObservedToolCall>,
    ) -> LlmGenerationResult {
        let entries = calls.iter().map(tool_call_input).collect();
        generation_result(
            request,
            LlmGenerationStatus::Succeeded,
            finish,
            entries,
            calls,
        )
    }

    fn final_turn(request: &LlmGenerationRequest) -> LlmGenerationResult {
        generation_result(
            request,
            LlmGenerationStatus::Succeeded,
            LlmFinish::Stop,
            vec![message_input(
                ContextMessageRole::Assistant,
                BlobRef::from_bytes(b"answer"),
            )],
            Vec::new(),
        )
    }

    /// What a provider requires of a request: each call answered by the entries
    /// right after it, and each result answering a call.
    fn assert_tool_calls_answered(entries: &[ContextEntry]) {
        let mut open = BTreeSet::new();
        for entry in entries {
            match &entry.kind {
                ContextEntryKind::ToolCall { call_id, .. } => {
                    open.insert(call_id.clone());
                }
                ContextEntryKind::ToolResult { call_id, .. } => {
                    assert!(
                        open.remove(call_id),
                        "result {call_id} answers no open call"
                    );
                }
                ContextEntryKind::Message { .. } => {
                    assert!(open.is_empty(), "calls {open:?} unanswered at {entry:?}");
                }
                _ => {}
            }
        }
        assert!(open.is_empty(), "calls {open:?} unanswered at the end");
    }

    fn entry_labels(entries: &[ContextEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| match (&entry.kind, &entry.source) {
                (ContextEntryKind::ToolCall { call_id, .. }, _) => format!("call:{call_id}"),
                (ContextEntryKind::ToolResult { call_id, .. }, _) => format!("result:{call_id}"),
                (_, ContextEntrySource::RunInput { .. }) => "input".to_owned(),
                (_, ContextEntrySource::Steering { .. }) => "steer".to_owned(),
                (_, ContextEntrySource::Tool { .. }) => "media".to_owned(),
                (_, ContextEntrySource::AssistantOutput { .. }) => "answer".to_owned(),
                _ => "note".to_owned(),
            })
            .collect()
    }

    fn append_note(logged: &mut LoggedDrive, key: &str) {
        logged.admit(CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key: ContextEntryKey::new(key),
            entry: message_input(
                ContextMessageRole::User,
                BlobRef::from_bytes(key.as_bytes()),
            ),
        });
    }

    fn decide_all_approvals(logged: &mut LoggedDrive, _run_id: RunId, count: u64) {
        for number in 1..=count {
            logged.admit(CoreAgentCommand::RespondInteraction(
                crate::InteractionResponseCommand {
                    interaction_id: crate::InteractionId::new(format!("interaction_{number}")),
                    action: crate::InteractionAction::Accept,
                    note: None,
                    responded_by: None,
                    values: Default::default(),
                    delivery: None,
                    response: None,
                },
            ));
        }
    }

    /// A run dispatching one batch of `call_ids`, with a tool for them installed.
    fn logged_batch(
        config: SessionConfig,
        call_ids: &[&str],
    ) -> (LoggedDrive, ToolInvocationBatchRequest) {
        let mut logged = LoggedDrive::open(config, &["fn_a"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            call_ids
                .iter()
                .map(|call_id| observed_call(call_id, "fn_a"))
                .collect(),
        ));
        let batch = logged.until_tools();
        (logged, batch)
    }

    fn logged_call_result(
        logged: &mut LoggedDrive,
        batch_id: crate::ToolBatchId,
        result: ToolInvocationResult,
    ) {
        let action = logged
            .drive
            .resume_tool_call(batch_id, result, 80)
            .expect("call result");
        logged.commit(action);
    }

    fn question_effect() -> ToolEffect {
        crate::interaction_request_effect(
            "Which pattern?",
            &[crate::InteractionField {
                id: "pattern".to_owned(),
                title: None,
                description: None,
                required: true,
                input: crate::InteractionFieldInput::Choice {
                    options: vec![crate::InteractionChoice {
                        value: "glider".to_owned(),
                        label: None,
                    }],
                    multiple: false,
                    allow_other: true,
                },
            }],
        )
    }

    /// A run whose one call asked a question, stopped after its final turn.
    fn question_asked_and_run_completed() -> LoggedDrive {
        let (mut logged, batch) = logged_batch(config(), &["call_q"]);
        logged_call_result(
            &mut logged,
            batch.batch_id,
            per_call_result(
                &batch.calls[0].call_id,
                ToolCallStatus::Succeeded,
                vec![question_effect()],
            ),
        );
        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        logged
    }

    fn answer(action: crate::InteractionAction, submission: &str) -> CoreAgentCommand {
        CoreAgentCommand::RespondInteraction(crate::InteractionResponseCommand {
            interaction_id: crate::InteractionId::new("interaction_1"),
            action,
            values: if action == crate::InteractionAction::Accept {
                BTreeMap::from([(
                    "pattern".to_owned(),
                    crate::InteractionValue::Text("acorn".to_owned()),
                )])
            } else {
                Default::default()
            },
            note: None,
            responded_by: None,
            response: None,
            delivery: Some(crate::InteractionDelivery {
                submission_id: crate::SubmissionId::new(submission),
                input: user_input(BlobRef::from_bytes(b"> Which pattern?\n\nacorn")),
                run_config: run_config(),
            }),
        })
    }

    #[test]
    fn a_question_outlives_its_run_and_its_answer_starts_one_run() {
        let mut logged = question_asked_and_run_completed();
        assert_eq!(logged.last_run().status, RunStatus::Completed);
        let open = logged
            .drive
            .state()
            .interactions
            .get(&crate::InteractionId::new("interaction_1"))
            .expect("the question stays open");
        assert_eq!(open.request.kind, crate::InteractionKind::Input);
        assert!(!open.request.is_blocking());

        let entries = logged.admit(answer(crate::InteractionAction::Accept, "answer-1"));
        assert_eq!(
            event_kinds(&entries),
            [
                crate::core::codec::event_kind::INTERACTION_RESPONDED,
                crate::core::codec::event_kind::RUN_ACCEPTED,
            ]
        );
        assert!(logged.drive.state().interactions.is_empty());
        assert_eq!(
            logged.drive.state().runs.queued.len()
                + usize::from(logged.drive.state().runs.active.is_some()),
            1,
            "one run carries the answer"
        );

        // A retried answer whose run already exists changes nothing.
        let retried = logged
            .drive
            .admit_command(answer(crate::InteractionAction::Accept, "answer-1"), 90)
            .expect("a retry is accepted");
        assert!(!matches!(retried, CoreAgentAction::AppendEvents { .. }));
        logged.assert_replays(|_| {});
    }

    #[test]
    fn an_answer_steers_the_run_that_is_active() {
        let mut logged = question_asked_and_run_completed();
        logged.request_run(b"next");
        let _ = logged.until_generate();
        let active = logged
            .drive
            .state()
            .runs
            .active
            .as_ref()
            .expect("active")
            .run_id;

        let entries = logged.admit(answer(crate::InteractionAction::Accept, "answer-1"));
        assert_eq!(
            event_kinds(&entries),
            [
                crate::core::codec::event_kind::INTERACTION_RESPONDED,
                crate::core::codec::event_kind::RUN_STEERING_ACCEPTED,
            ]
        );
        assert_eq!(
            logged
                .drive
                .state()
                .runs
                .active
                .as_ref()
                .expect("active")
                .run_id,
            active
        );
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_decline_after_the_run_ended_only_closes_the_question() {
        let mut logged = question_asked_and_run_completed();
        let entries = logged.admit(answer(crate::InteractionAction::Decline, "decline-1"));
        assert_eq!(
            event_kinds(&entries),
            [crate::core::codec::event_kind::INTERACTION_RESPONDED]
        );
        assert!(logged.drive.state().runs.active.is_none());
        assert!(logged.drive.state().interactions.is_empty());

        let error = logged
            .drive
            .admit_command(answer(crate::InteractionAction::Accept, "answer-2"), 90)
            .expect_err("already settled");
        let CoreAgentDriveError::Command(CommandError::Rejected(rejection)) = error else {
            panic!("expected a rejection, got {error:?}");
        };
        assert_eq!(
            rejection.kind,
            crate::CommandRejectionKind::InteractionAlreadySettled
        );
    }

    #[test]
    fn an_accepted_answer_must_match_the_fields_and_carry_its_input() {
        let mut logged = question_asked_and_run_completed();
        let CoreAgentCommand::RespondInteraction(mut command) =
            answer(crate::InteractionAction::Accept, "answer-1")
        else {
            unreachable!()
        };
        let mut without_values = command.clone();
        without_values.values.clear();
        let mut without_delivery = command.clone();
        without_delivery.delivery = None;
        for invalid in [without_values, without_delivery] {
            let error = logged
                .drive
                .admit_command(CoreAgentCommand::RespondInteraction(invalid), 90)
                .expect_err("refused");
            let CoreAgentDriveError::Command(CommandError::Rejected(rejection)) = error else {
                panic!("expected a rejection, got {error:?}");
            };
            assert_eq!(rejection.kind, crate::CommandRejectionKind::Invalid);
        }
        command.note = Some("thanks".to_owned());
        logged.admit(CoreAgentCommand::RespondInteraction(command));
        assert!(logged.drive.state().interactions.is_empty());
    }

    #[test]
    fn a_question_over_the_open_limit_fails_its_call() {
        let (mut logged, batch) = logged_batch(config(), &["call_q"]);
        for number in 1..=crate::MAX_OPEN_INTERACTIONS as u64 {
            let id = crate::InteractionId::new(format!("interaction_{number}"));
            logged.drive.state.interactions.insert(
                id.clone(),
                crate::InteractionRecord {
                    request: crate::InteractionRequest {
                        interaction_id: id,
                        run_id: RunId::new(99),
                        kind: crate::InteractionKind::Input,
                        subject: crate::InteractionSubject::Question {
                            message: "earlier".to_owned(),
                        },
                        fields: Vec::new(),
                        continuation: crate::InteractionContinuation::Input,
                    },
                    requested_at_ms: 1,
                    status: crate::InteractionStatus::Open,
                    values: Default::default(),
                    note: None,
                    responded_by: None,
                },
            );
            logged.drive.state.id_cursors.last_interaction_id = number;
        }
        let entries = {
            let action = logged
                .drive
                .resume_tool_call(
                    batch.batch_id,
                    per_call_result(
                        &batch.calls[0].call_id,
                        ToolCallStatus::Succeeded,
                        vec![question_effect()],
                    ),
                    80,
                )
                .expect("call result");
            logged.commit(action)
        };
        let completed = completed_results(&entries);
        let result = completed.get("call_q").expect("the call completed");
        assert_eq!(result.status, ToolCallStatus::Failed);
        assert_eq!(result.error_ref, Some(crate::interaction_limit_ref()));
        assert_eq!(
            logged.drive.state().interactions.len(),
            crate::MAX_OPEN_INTERACTIONS
        );
    }

    fn succeeded_result(call_id: &crate::ToolCallId) -> ToolInvocationResult {
        per_call_result(call_id, ToolCallStatus::Succeeded, Vec::new())
    }

    fn result_with_media(call_id: &crate::ToolCallId, name: &str) -> ToolInvocationResult {
        let mut result = succeeded_result(call_id);
        result.model_visible_context_entries.push(
            crate::media::MediaDescriptor::new(
                BlobRef::from_bytes(name.as_bytes()),
                "image/png",
                Some(name),
            )
            .expect("admitted descriptor")
            .context_entry(),
        );
        result
    }

    #[test]
    fn steering_during_generation_waits_for_the_results_of_the_turns_calls() {
        let mut logged = LoggedDrive::open(config(), &["fn_a"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"steer");
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_a", "fn_a")],
        ));

        let batch = logged.until_tools();
        assert_eq!(
            entry_labels(&logged.drive.state().context.entries),
            ["input", "call:call_a"]
        );

        // Planning again mid-batch writes nothing either, with the call still open.
        logged.steer(batch.run_id, b"steer again");
        assert!(matches!(logged.pump(), CoreAgentAction::InvokeTools { .. }));
        assert_eq!(logged.drive.state().context.entries.len(), 2);

        logged_call_result(
            &mut logged,
            batch.batch_id,
            succeeded_result(&batch.calls[0].call_id),
        );
        let next = logged.until_generate();
        assert_tool_calls_answered(openai_items(&next));
        assert_eq!(
            entry_labels(&logged.drive.state().context.entries),
            ["input", "call:call_a", "result:call_a", "steer", "steer"]
        );
        logged.assert_replays(|_| {});
    }

    #[test]
    fn steering_during_a_runtime_approval_wait_lands_behind_the_gated_results() {
        let (mut logged, batch) = gated_runtime_dispatch(&["call_m"]);
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                batch.batch_id,
                vec![runtime_mcp_approval(&batch.calls[0].call_id)],
                75,
            )
            .expect("park");
        logged.commit(parked);
        logged.steer(batch.run_id, b"steer");
        assert_eq!(await_wake(logged.drive.state(), u64::MAX), None);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        // The decision unparks the run with the gated call still pending.
        decide_all_approvals(&mut logged, batch.run_id, 1);
        let redispatch = logged.until_tools();
        assert_eq!(
            entry_labels(&logged.drive.state().context.entries),
            ["input", "call:call_m"]
        );

        logged_call_result(
            &mut logged,
            redispatch.batch_id,
            succeeded_result(&redispatch.calls[0].call_id),
        );
        let next = logged.until_generate();
        assert_tool_calls_answered(openai_items(&next));
        assert_eq!(
            entry_labels(&logged.drive.state().context.entries),
            ["input", "call:call_m", "result:call_m", "steer"]
        );
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_context_append_during_a_batch_renders_behind_the_group_and_keeps_its_place_in_the_log() {
        let (mut logged, batch) = logged_batch(config(), &["call_a", "call_b"]);
        append_note(&mut logged, "client.note");
        logged_call_result(
            &mut logged,
            batch.batch_id,
            succeeded_result(&batch.calls[0].call_id),
        );
        append_note(&mut logged, "client.later");
        logged_call_result(
            &mut logged,
            batch.batch_id,
            succeeded_result(&batch.calls[1].call_id),
        );

        let next = logged.until_generate();
        assert_eq!(
            entry_labels(&logged.drive.state().context.entries),
            [
                "input",
                "call:call_a",
                "call:call_b",
                "note",
                "note",
                "result:call_a",
                "result:call_b"
            ]
        );
        assert_tool_calls_answered(openai_items(&next));
        assert_eq!(
            entry_labels(openai_items(&next)),
            [
                "input",
                "call:call_a",
                "call:call_b",
                "result:call_a",
                "result:call_b",
                "note",
                "note"
            ]
        );

        // The next turn extends what the last request carried: the prefix is stable.
        let sent = openai_items(&next).to_vec();
        logged.resume(final_turn(&next));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        logged.request_run(b"more");
        let later = logged.until_generate();
        assert_eq!(openai_items(&later)[..sent.len()], sent[..]);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_context_append_during_a_runtime_approval_wait_renders_behind_the_group() {
        let (mut logged, batch) = gated_runtime_dispatch(&["call_m"]);
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                batch.batch_id,
                vec![runtime_mcp_approval(&batch.calls[0].call_id)],
                75,
            )
            .expect("park");
        logged.commit(parked);
        append_note(&mut logged, "client.note");
        decide_all_approvals(&mut logged, batch.run_id, 1);
        let redispatch = logged.until_tools();
        logged_call_result(
            &mut logged,
            redispatch.batch_id,
            succeeded_result(&redispatch.calls[0].call_id),
        );

        let next = logged.until_generate();
        assert_eq!(
            entry_labels(openai_items(&next)),
            ["input", "call:call_m", "result:call_m", "note"]
        );
        logged.assert_replays(|_| {});
    }

    #[test]
    fn media_of_parallel_calls_renders_behind_all_of_the_groups_results() {
        let (mut logged, batch) = logged_batch(config(), &["call_a", "call_b"]);
        append_note(&mut logged, "client.note");
        logged_call_result(
            &mut logged,
            batch.batch_id,
            result_with_media(&batch.calls[0].call_id, "a.png"),
        );
        logged_call_result(
            &mut logged,
            batch.batch_id,
            result_with_media(&batch.calls[1].call_id, "b.png"),
        );

        let next = logged.until_generate();
        assert_eq!(
            entry_labels(&logged.drive.state().context.entries),
            [
                "input",
                "call:call_a",
                "call:call_b",
                "note",
                "result:call_a",
                "media",
                "result:call_b",
                "media"
            ]
        );
        assert_tool_calls_answered(openai_items(&next));
        assert_eq!(
            entry_labels(openai_items(&next)),
            [
                "input",
                "call:call_a",
                "call:call_b",
                "result:call_a",
                "result:call_b",
                "note",
                "media",
                "media"
            ]
        );
        logged.assert_replays(|_| {});
    }

    #[test]
    fn compaction_of_a_group_with_an_append_sees_it_adjacent() {
        let (mut logged, batch) =
            logged_batch(standalone_compaction_config(None, None), &["call_a"]);
        append_note(&mut logged, "client.note");
        logged_call_result(
            &mut logged,
            batch.batch_id,
            succeeded_result(&batch.calls[0].call_id),
        );
        let next = logged.until_generate();
        logged.resume(final_turn(&next));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        logged.admit(CoreAgentCommand::CompactContext);
        let CoreAgentAction::CompactContext { request } = logged.pump() else {
            panic!("expected a compaction");
        };
        assert_eq!(
            entry_labels(&request.request.context.entries),
            ["input", "call:call_a", "result:call_a", "note", "answer"]
        );
        assert_tool_calls_answered(&request.request.context.entries);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_compaction_cut_behind_a_group_keeps_a_later_turn_and_its_input() {
        let (mut logged, batch) =
            logged_batch(standalone_compaction_config(None, None), &["call_a"]);
        append_note(&mut logged, "client.note");
        logged_call_result(
            &mut logged,
            batch.batch_id,
            succeeded_result(&batch.calls[0].call_id),
        );
        let next = logged.until_generate();
        logged.resume(tool_call_turn(
            &next,
            LlmFinish::ToolCalls,
            vec![observed_call("call_b", "fn_a")],
        ));
        let second = logged.until_tools();
        logged_call_result(
            &mut logged,
            second.batch_id,
            succeeded_result(&second.calls[0].call_id),
        );
        let last = logged.until_generate();
        logged.resume(final_turn(&last));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        let state = logged.drive.state();
        let covered = crate::core::components::context::standalone_prefix_ids(state);
        let entries = crate::core::components::context::context_entries_by_id(state, &covered)
            .expect("covered entries");
        assert_eq!(
            entry_labels(&entries),
            ["input", "call:call_a", "result:call_a", "note"]
        );
    }

    fn context_kinds(drive: &CoreAgentDrive) -> Vec<String> {
        drive
            .state()
            .context
            .entries
            .iter()
            .map(|entry| match &entry.kind {
                ContextEntryKind::ToolCall { call_id, .. } => format!("call:{call_id}"),
                ContextEntryKind::ToolResult { call_id, .. } => format!("result:{call_id}"),
                ContextEntryKind::Message { role } => format!("{role:?}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn stop_and_unknown_finishes_with_calls_run_them() {
        for finish in [LlmFinish::Stop, LlmFinish::Unknown, LlmFinish::ToolCalls] {
            let mut logged = LoggedDrive::open(config(), &["tool_a"]);
            logged.request_run(b"input");
            let request = logged.until_generate();
            logged.resume(tool_call_turn(
                &request,
                finish,
                vec![observed_call("call_a", "tool_a")],
            ));
            let batch = logged.until_tools();
            assert_eq!(batch.calls[0].call_id.as_str(), "call_a");
            let results = completed_tool_result(&batch);
            let action = logged
                .drive
                .resume_tool_batch(results, 80)
                .expect("resume batch");
            logged.commit(action);
            let next = logged.until_generate();
            assert_tool_calls_answered(openai_items(&next));
            logged.assert_replays(|_| {});
        }
    }

    #[test]
    fn a_tool_call_finish_with_nothing_to_run_fails_instead_of_resending() {
        let mut logged = LoggedDrive::open(config(), &["tool_a"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(generation_result(
            &request,
            LlmGenerationStatus::Succeeded,
            LlmFinish::ToolCalls,
            Vec::new(),
            Vec::new(),
        ));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        let run = logged.last_run();
        assert_eq!(run.status, RunStatus::Failed);
        let failure = run.failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::ModelFailure);
        assert_eq!(
            failure.message_ref,
            Some(crate::unusable_tool_calls_failure_ref())
        );
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_tool_call_finish_carrying_only_approvals_parks_for_them() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        let mut result = generation_result(
            &request,
            LlmGenerationStatus::Succeeded,
            LlmFinish::ToolCalls,
            Vec::new(),
            Vec::new(),
        );
        result.facts.approval_requests = vec![crate::ObservedApprovalRequest {
            subject: crate::InteractionSubject::McpToolCall {
                server_id: "crm".to_owned(),
                server_label: "crm".to_owned(),
                tool_name: "send".to_owned(),
                arguments_ref: BlobRef::from_bytes(b"{}"),
            },
            continuation: crate::InteractionContinuation::ProviderMcp {
                provider_request_id: "mcpr_1".to_owned(),
            },
        }];
        logged.resume(result);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_eq!(
            logged.drive.state().runs.active.as_ref().unwrap().status,
            RunStatus::Parked
        );
    }

    #[test]
    fn a_call_id_used_twice_fails_the_turn_with_nothing_to_answer() {
        let mut logged = LoggedDrive::open(config(), &["tool_a"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![
                observed_call("call_a", "tool_a"),
                observed_call("call_a", "tool_a"),
            ],
        ));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_eq!(logged.last_run().status, RunStatus::Failed);
        assert_eq!(context_kinds(&logged.drive), ["User"]);
        logged.assert_replays(|_| {});
    }

    /// Which model reads retained reasoning is the provider's call. A session can go
    /// back to its own model after an override, edit its document, and queue a run
    /// behind one that is still producing that state.
    #[test]
    fn retained_native_state_goes_to_any_model_on_the_route() {
        let reasoning = || ContextEntryInput {
            kind: ContextEntryKind::ReasoningState,
            ..message_input(ContextMessageRole::Assistant, BlobRef::from_bytes(b"why"))
        };
        let carries_reasoning = |request: &LlmGenerationRequest| {
            request
                .request
                .context
                .entries
                .iter()
                .any(|entry| entry.kind == ContextEntryKind::ReasoningState)
        };
        let mut logged = LoggedDrive::open(config(), &[]);
        let session_model = logged
            .drive
            .state()
            .lifecycle
            .config
            .as_ref()
            .unwrap()
            .model
            .clone();
        let other_model = ModelSelection {
            model: "another-model".into(),
            ..session_model.clone()
        };
        logged.admit(request_run_command(
            None,
            user_input(BlobRef::from_bytes(b"first")),
            RunConfig {
                model_override: Some(other_model.clone()),
                ..RunConfig::default()
            },
        ));
        let first = logged.until_generate();
        assert_eq!(first.request.model, other_model);
        // Queued while the first run has no retained state yet.
        logged.request_run(b"queued on the session's model");
        logged.resume(generation_result(
            &first,
            LlmGenerationStatus::Succeeded,
            LlmFinish::Stop,
            vec![
                reasoning(),
                message_input(ContextMessageRole::Assistant, BlobRef::from_bytes(b"one")),
            ],
            Vec::new(),
        ));
        let queued = logged.until_generate();
        assert_eq!(queued.request.model, session_model);
        assert!(carries_reasoning(&queued));
        logged.resume(generation_result(
            &queued,
            LlmGenerationStatus::Succeeded,
            LlmFinish::Stop,
            vec![
                reasoning(),
                message_input(ContextMessageRole::Assistant, BlobRef::from_bytes(b"two")),
            ],
            Vec::new(),
        ));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        let mut edited = logged.drive.state().lifecycle.config.clone().unwrap();
        edited.limits.max_turns = Some(5);
        logged.admit(CoreAgentCommand::ReplaceSessionConfig {
            expected_revision: None,
            config: edited.clone(),
        });
        edited.model = other_model.clone();
        logged.admit(CoreAgentCommand::ReplaceSessionConfig {
            expected_revision: None,
            config: edited,
        });
        logged.request_run(b"on the edited document");
        let edited_run = logged.until_generate();
        assert_eq!(edited_run.request.model, other_model);
        assert!(carries_reasoning(&edited_run));
        logged.assert_replays(|_| {});
    }

    #[test]
    fn only_a_queued_turn_puts_tool_calls_in_context() {
        let call = observed_call("call_a", "tool_a");
        let reasoning = ContextEntryInput {
            kind: ContextEntryKind::ReasoningState,
            ..message_input(ContextMessageRole::Assistant, BlobRef::from_bytes(b"why"))
        };
        for (status, finish) in [
            (LlmGenerationStatus::Failed, LlmFinish::Failed),
            (LlmGenerationStatus::Succeeded, LlmFinish::Length),
            (LlmGenerationStatus::Succeeded, LlmFinish::ContentFilter),
            (LlmGenerationStatus::Rejected, LlmFinish::Failed),
        ] {
            // A rejected request takes the input it carried out with it.
            let expected: &[&str] = if status == LlmGenerationStatus::Rejected {
                &["ReasoningState"]
            } else {
                &["User", "ReasoningState"]
            };
            let mut logged = LoggedDrive::open(config(), &["tool_a"]);
            logged.request_run(b"input");
            let request = logged.until_generate();
            logged.resume(generation_result(
                &request,
                status,
                finish,
                vec![reasoning.clone(), tool_call_input(&call)],
                vec![call.clone()],
            ));
            assert!(matches!(logged.pump(), CoreAgentAction::Idle));
            assert_eq!(logged.last_run().status, RunStatus::Failed);
            assert_eq!(context_kinds(&logged.drive), expected);
            logged.request_run(b"next");
            let next = logged.until_generate();
            assert_tool_calls_answered(openai_items(&next));
        }
    }

    #[test]
    fn force_cancelling_a_parked_batch_answers_its_calls_and_keeps_finished_siblings() {
        let mut logged = LoggedDrive::open(config(), &["tool_a", "await"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![
                observed_call("call_sibling", "tool_a"),
                observed_call("call_wait", "await"),
            ],
        ));
        let batch = logged.until_tools();
        insert_wait_promise(&mut logged.drive, batch.run_id);
        let sibling = per_call_result(
            &batch.calls[0].call_id,
            ToolCallStatus::Succeeded,
            Vec::new(),
        );
        let sibling_content = sibling.model_visible_context_entries[0].content.clone();
        let parked = logged
            .drive
            .resume_tool_batch_outcome(
                ToolBatchOutcome::Parked {
                    batch_id: batch.batch_id,
                    call_id: batch.calls[1].call_id.clone(),
                    completed_results: vec![sibling],
                    spec: wait_await_spec(),
                },
                80,
            )
            .expect("defer");
        logged.commit(parked);
        let run_id = batch.run_id;
        logged.admit(CoreAgentCommand::CancelRun {
            run_id,
            requested_by: None,
        });

        let entries = logged.admit(CoreAgentCommand::ForceCancelRun { run_id });
        assert!(matches!(
            entries[0].event,
            CoreAgentEvent::Context(ContextEvent::EntriesApplied { .. })
        ));
        assert_eq!(logged.last_run().status, RunStatus::Cancelled);
        let state = logged.drive.state();
        let results = state
            .context
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, ContextEntryKind::ToolResult { .. }))
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].content, sibling_content);
        assert_eq!(
            results[1].content.content_ref,
            crate::cancelled_tool_result_ref()
        );

        logged.assert_replays(|replayed| insert_wait_promise(replayed, run_id));
        logged.request_run(b"next");
        let next = logged.until_generate();
        assert_tool_calls_answered(openai_items(&next));
    }

    fn event_kinds(entries: &[CoreAgentEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap().event.kind)
            .collect()
    }

    fn hosted_approval_request() -> crate::ObservedApprovalRequest {
        crate::ObservedApprovalRequest {
            subject: crate::InteractionSubject::McpToolCall {
                server_id: "crm".to_owned(),
                server_label: "crm".to_owned(),
                tool_name: "send".to_owned(),
                arguments_ref: BlobRef::from_bytes(b"{}"),
            },
            continuation: crate::InteractionContinuation::ProviderMcp {
                provider_request_id: "mcpr_1".to_owned(),
            },
        }
    }

    fn hosted_approval_decision(_run_id: RunId) -> CoreAgentCommand {
        CoreAgentCommand::RespondInteraction(crate::InteractionResponseCommand {
            interaction_id: crate::InteractionId::new("interaction_1"),
            action: crate::InteractionAction::Accept,
            note: None,
            responded_by: None,
            values: Default::default(),
            delivery: None,
            response: Some(ContextEntryInput {
                kind: ContextEntryKind::McpApprovalResponse {
                    approval_request_id: "mcpr_1".to_owned(),
                    approve: true,
                },
                ..message_input(ContextMessageRole::User, BlobRef::from_bytes(b"approve"))
            }),
        })
    }

    /// A runtime approval park: a turn whose one MCP call waits on a decision.
    fn runtime_approval_parked() -> (LoggedDrive, ToolInvocationBatchRequest) {
        let mut logged = LoggedDrive::open(config(), &[]);
        let mcp = runtime_inject_mcp_tool("mcp_echo", crate::RemoteMcpApprovalPolicy::Always);
        logged.admit(CoreAgentCommand::ReplaceTools {
            expected_revision: None,
            tools: BTreeMap::from([(mcp.id.clone(), mcp)]),
        });
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_m", "mcp_echo__hello")],
        ));
        let batch = logged.until_tools();
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                batch.batch_id,
                vec![runtime_mcp_approval(&batch.calls[0].call_id)],
                75,
            )
            .expect("park");
        logged.commit(parked);
        (logged, batch)
    }

    /// A logged run whose one model turn called the injected gated server with
    /// each of `call_ids`, dispatched and not yet parked.
    fn gated_runtime_dispatch(call_ids: &[&str]) -> (LoggedDrive, ToolInvocationBatchRequest) {
        let mut logged = LoggedDrive::open(config(), &[]);
        let mcp = runtime_inject_mcp_tool("mcp_echo", crate::RemoteMcpApprovalPolicy::Always);
        logged.admit(CoreAgentCommand::ReplaceTools {
            expected_revision: None,
            tools: BTreeMap::from([(mcp.id.clone(), mcp)]),
        });
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            call_ids
                .iter()
                .map(|call_id| observed_call(call_id, "mcp_echo__hello"))
                .collect(),
        ));
        let batch = logged.until_tools();
        (logged, batch)
    }

    #[test]
    fn every_gated_call_of_a_dispatch_parks_the_run_once() {
        let (mut logged, batch) = gated_runtime_dispatch(&["call_m1", "call_m2"]);
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                batch.batch_id,
                batch
                    .calls
                    .iter()
                    .map(|call| runtime_mcp_approval(&call.call_id))
                    .collect(),
                75,
            )
            .expect("park");
        let entries = logged.commit(parked);
        assert_eq!(
            event_kinds(&entries),
            [
                crate::event_kind::INTERACTION_REQUESTED,
                crate::event_kind::INTERACTION_REQUESTED,
                crate::event_kind::INTERACTION_RUN_PARKED,
            ]
        );
        for number in [1, 2] {
            logged.admit(CoreAgentCommand::RespondInteraction(
                crate::InteractionResponseCommand {
                    interaction_id: crate::InteractionId::new(format!("interaction_{number}")),
                    action: crate::InteractionAction::Accept,
                    note: None,
                    responded_by: None,
                    values: Default::default(),
                    delivery: None,
                    response: None,
                },
            ));
        }
        let redispatch = logged.until_tools();
        assert_eq!(redispatch.calls.len(), 2);
        assert_eq!(injected_decision(&redispatch.calls[0]), Some(true));
        assert_eq!(injected_decision(&redispatch.calls[1]), Some(true));
        logged.assert_replays(|_| {});
    }

    /// A store does not reduce, so a second park that reached it would leave a
    /// log no reload could get past.
    #[test]
    fn a_second_park_of_one_dispatch_is_refused_before_it_reaches_the_log() {
        let (mut logged, batch) = gated_runtime_dispatch(&["call_m1", "call_m2"]);
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                batch.batch_id,
                vec![runtime_mcp_approval(&batch.calls[0].call_id)],
                75,
            )
            .expect("first park");
        logged.commit(parked);

        let second = logged.drive.request_runtime_mcp_approvals(
            batch.batch_id,
            vec![runtime_mcp_approval(&batch.calls[1].call_id)],
            76,
        );
        assert!(matches!(
            second,
            Err(CoreAgentDriveError::Domain(
                DomainError::InvariantViolation(_)
            ))
        ));
        logged.assert_replays(|_| {});
    }

    /// A park never discards a sibling's result, because this is accepted: throwing
    /// the result away would only run the call again after the decision.
    #[test]
    fn a_sibling_result_commits_while_the_run_is_parked_on_approval() {
        let (mut logged, batch) = gated_runtime_dispatch(&["call_m1", "call_m2"]);
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                batch.batch_id,
                vec![runtime_mcp_approval(&batch.calls[0].call_id)],
                75,
            )
            .expect("park");
        logged.commit(parked);

        let sibling = logged
            .drive
            .resume_tool_call(
                batch.batch_id,
                per_call_result(
                    &batch.calls[1].call_id,
                    ToolCallStatus::Succeeded,
                    Vec::new(),
                ),
                76,
            )
            .expect("result while parked");
        logged.commit(sibling);
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.status, RunStatus::Parked);
        assert_eq!(
            run.tool_batches[&batch.batch_id].calls[1].status,
            ToolCallStatus::Succeeded
        );
        logged.assert_replays(|_| {});
    }

    /// A logged declared-session run whose one model turn made `calls`, with `agent_run`
    /// joined, `agent_delegate` promise-bearing, `mcp_echo` gated and the rest plain.
    fn mixed_dispatch(calls: &[&str]) -> (LoggedDrive, ToolInvocationBatchRequest) {
        let declaration = |name: &str, completion| {
            crate::WorkflowToolDeclaration::new(
                WorkflowToolDefinition {
                    workflow_tool_id: WorkflowToolId::new(name),
                    schema_revision: 1,
                    semantic_type: format!("test.{name}.v1"),
                    tool: test_tool_spec(name),
                },
                crate::WorkflowToolTarget::Bound {
                    receiver: WorkflowEndpointRef {
                        workflow_id: format!("receiver-{name}"),
                        workflow_kind: "test.worker".to_owned(),
                    },
                    dispatch: crate::BoundWorkflowToolDispatch::Push,
                },
                completion,
            )
        };
        let mut logged = LoggedDrive {
            drive: CoreAgentDrive::from_replayed(
                SessionId::new("session-mixed"),
                CoreAgentState::new(),
            ),
            log: Vec::new(),
        };
        logged.admit(CoreAgentCommand::OpenDeclaredSession {
            config: config(),
            session_universe_id: uuid::Uuid::from_u128(7),
            workflow_tools: crate::DeclaredSessionWorkflowTools::v1(
                None,
                vec![
                    declaration(
                        "agent_run",
                        crate::WorkflowToolCompletion::Joined {
                            reply_schema_ref: None,
                            deadline_after_ms: Some(60_000),
                        },
                    ),
                    declaration(
                        "agent_delegate",
                        crate::WorkflowToolCompletion::Promises {
                            reply_schema_ref: None,
                            deadline_after_ms: Some(60_000),
                            max_promises: 1,
                            key_source: crate::WorkflowToolCompletionKeySource::Reply,
                        },
                    ),
                ],
            ),
        });
        let tools = [
            "agent_run",
            "agent_delegate",
            "tool_a",
            crate::SLEEP_TOOL_ID,
            AWAIT_TOOL_ID,
        ]
        .map(test_tool_spec)
        .into_iter()
        .chain([runtime_inject_mcp_tool(
            "mcp_echo",
            crate::RemoteMcpApprovalPolicy::Always,
        )])
        .map(|tool| (tool.id.clone(), tool))
        .collect();
        logged.admit(CoreAgentCommand::ReplaceTools {
            expected_revision: None,
            tools,
        });
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            calls
                .iter()
                .enumerate()
                .map(|(index, name)| observed_call(&format!("call_{index}"), name))
                .collect(),
        ));
        let batch = logged.until_tools();
        (logged, batch)
    }

    fn timer_result(call: &crate::ToolInvocationCallRequest) -> ToolInvocationResult {
        per_call_result(
            &call.call.call_id,
            ToolCallStatus::Succeeded,
            vec![crate::promise_create_effect(
                &PromiseId::from_number(call.promise_id_base),
                &crate::PromiseSource::Timer {
                    fire_at_ms: u64::MAX,
                },
                None,
            )],
        )
    }

    /// What the runtime returns for a workflow-tool call that drew this promise.
    fn invoked_result(
        request: &ToolInvocationBatchRequest,
        call: &ToolInvocationRequest,
        promise_id: &PromiseId,
    ) -> ToolInvocationResult {
        let binding = &call.workflow_tool.as_ref().expect("workflow tool").binding;
        let invocation = WorkflowToolInvocation {
            invocation_id: crate::WorkflowToolInvocationId::for_call(
                binding.session_universe_id,
                &request.session_id,
                request.run_id,
                request.turn_id,
                request.batch_id,
                &call.call_id,
                &binding.binding_fingerprint,
            ),
            workflow_tool_id: binding.definition.workflow_tool_id.clone(),
            semantic_type: binding.definition.semantic_type.clone(),
            schema_revision: binding.definition.schema_revision,
            binding_fingerprint: binding.binding_fingerprint.clone(),
            session_universe_id: binding.session_universe_id,
            session_id: request.session_id.clone(),
            run_id: request.run_id,
            turn_id: request.turn_id,
            tool_batch_id: request.batch_id,
            tool_call_id: call.call_id.clone(),
            arguments_ref: call.arguments_ref.clone(),
            execution_context_ref: None,
            completion_promises: Some(BTreeMap::from([(
                crate::REPLY_COMPLETION_KEY.to_owned(),
                promise_id.clone(),
            )])),
        };
        per_call_result(
            &call.call_id,
            ToolCallStatus::Succeeded,
            vec![crate::with_completion_deadline(
                crate::workflow_tool_invoke_effect(&invocation),
                Some(60_090),
            )],
        )
    }

    fn pending_call_ids(request: &ToolInvocationBatchRequest) -> Vec<&str> {
        request
            .calls
            .iter()
            .map(|call| call.call_id.as_str())
            .collect()
    }

    fn completed_results(entries: &[CoreAgentEntry]) -> BTreeMap<String, &crate::ToolCallResult> {
        entries
            .iter()
            .filter_map(|entry| match &entry.event {
                CoreAgentEvent::Tool(ToolEvent::CallCompleted { result, .. }) => {
                    Some((result.call_id.as_str().to_owned(), result))
                }
                _ => None,
            })
            .collect()
    }

    /// The call failed with `error_ref`, and the model reads that same text.
    fn assert_failed_with(result: &crate::ToolCallResult, error_ref: BlobRef) {
        assert_eq!(result.status, ToolCallStatus::Failed);
        assert_eq!(result.error_ref.as_ref(), Some(&error_ref));
        assert_eq!(
            result.model_visible_context_entries[0].content.content_ref,
            error_ref
        );
    }

    /// One bad model argument used to fail the whole drive here, because these paths
    /// admitted a sibling's invocation without the session identity it needs.
    #[test]
    fn an_await_on_an_unknown_promise_beside_a_spawn_fails_only_the_await() {
        let (mut logged, batch) = mixed_dispatch(&["agent_delegate", AWAIT_TOOL_ID]);
        let spawned = PromiseId::from_number(batch.promise_id_base);
        let spawn = invoked_result(&batch, &batch.calls[0], &spawned);
        let action = logged
            .drive
            .resume_tool_batch_outcome(
                ToolBatchOutcome::Parked {
                    batch_id: batch.batch_id,
                    call_id: batch.calls[1].call_id.clone(),
                    completed_results: vec![spawn],
                    spec: AwaitSpec {
                        promise_ids: vec![PromiseId::from_number(99)],
                        mode: AwaitMode::All,
                        deadline_at_ms: None,
                    },
                },
                70,
            )
            .expect("an invalid await is that call's failure");
        let entries = logged.commit(action);
        let results = completed_results(&entries);
        assert_eq!(results["call_0"].status, ToolCallStatus::Succeeded);
        assert_failed_with(results["call_1"], crate::await_rejected_ref());
        assert!(
            logged
                .drive
                .state()
                .promises
                .promises
                .contains_key(&spawned)
        );
        assert!(
            !logged
                .drive
                .state()
                .workflow_tools
                .bound_invocations
                .is_empty()
        );
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert!(run.parked_tool_batch.is_none());
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_joined_call_beside_an_await_and_a_spawn_rejects_the_first_two_alone() {
        let (mut logged, batch) = mixed_dispatch(&["agent_run", "agent_delegate", AWAIT_TOOL_ID]);
        let joined = PromiseId::from_number(batch.promise_id_base);
        let spawned = PromiseId::from_number(batch.promise_id_base + 1);
        let run_call = invoked_result(&batch, &batch.calls[0], &joined);
        let spawn = invoked_result(&batch, &batch.calls[1], &spawned);
        let action = logged
            .drive
            .resume_tool_batch_outcome(
                ToolBatchOutcome::Parked {
                    batch_id: batch.batch_id,
                    call_id: batch.calls[2].call_id.clone(),
                    completed_results: vec![run_call, spawn],
                    spec: AwaitSpec {
                        promise_ids: vec![spawned.clone()],
                        mode: AwaitMode::All,
                        deadline_at_ms: None,
                    },
                },
                70,
            )
            .expect("a batch conflict is those calls' failure");
        let entries = logged.commit(action);
        let results = completed_results(&entries);
        assert_failed_with(results["call_0"], crate::await_batch_conflict_ref());
        assert_eq!(results["call_1"].status, ToolCallStatus::Succeeded);
        assert_failed_with(results["call_2"], crate::await_batch_conflict_ref());
        let promises = &logged.drive.state().promises.promises;
        assert!(!promises.contains_key(&joined));
        assert!(promises.contains_key(&spawned));
        logged.assert_replays(|_| {});
    }

    /// A logged run parked on one joined `agent_run` call.
    fn parked_on_joined_call() -> (LoggedDrive, ToolInvocationBatchRequest, PromiseId) {
        let (mut logged, batch) = mixed_dispatch(&["agent_run"]);
        let promise_id = PromiseId::from_number(batch.promise_id_base);
        let action = logged
            .drive
            .resume_tool_call(
                batch.batch_id,
                invoked_result(&batch, &batch.calls[0], &promise_id),
                70,
            )
            .expect("joined result");
        logged.commit(action);
        (logged, batch, promise_id)
    }

    fn unpark_joined(
        logged: &mut LoggedDrive,
        batch: &ToolInvocationBatchRequest,
        claim: AwaitOutcome,
    ) -> Vec<CoreAgentEntry> {
        logged.admit(CoreAgentCommand::UnparkToolBatch(UnparkToolBatchCommand {
            run_id: batch.run_id,
            batch_id: batch.batch_id,
            claim,
            claim_observed_at_ms: 50,
            output: ToolBatchUnparkOutput::JoinedWorkflowCalls {
                additional_context: Vec::new(),
            },
        }))
    }

    #[test]
    fn a_joined_call_reports_why_its_promise_ended() {
        let deadline = crate::promise_deadline_exceeded_ref();
        for (resolution, status, content_ref) in [
            (
                crate::PromiseResolution::Resolved { payload_ref: None },
                ToolCallStatus::Succeeded,
                crate::empty_success_ref(),
            ),
            (
                crate::PromiseResolution::Failed { error_ref: None },
                ToolCallStatus::Failed,
                crate::failed_without_detail_ref(),
            ),
            (
                crate::PromiseResolution::Failed {
                    error_ref: Some(deadline.clone()),
                },
                ToolCallStatus::Failed,
                deadline.clone(),
            ),
            (
                crate::PromiseResolution::Cancelled,
                ToolCallStatus::Cancelled,
                crate::receiver_cancelled_ref(),
            ),
        ] {
            let (mut logged, batch, promise_id) = parked_on_joined_call();
            logged.admit(CoreAgentCommand::ResolvePromise {
                promise_id,
                resolution,
            });
            let entries = unpark_joined(&mut logged, &batch, AwaitOutcome::Terminal);
            let results = completed_results(&entries);
            let result = results["call_0"];
            assert_eq!(result.status, status);
            assert_eq!(
                result.model_visible_context_entries[0].content.content_ref,
                content_ref
            );
            logged.assert_replays(|_| {});
        }
    }

    /// A run cancel is the common way a parked join ends, and the next run reads this
    /// text: it must not say the tool cannot be used.
    #[test]
    fn a_run_cancelled_while_parked_on_a_joined_call_says_it_was_cancelled() {
        let (mut logged, batch, promise_id) = parked_on_joined_call();
        logged.admit(CoreAgentCommand::CancelRun {
            run_id: batch.run_id,
            requested_by: None,
        });
        let entries = unpark_joined(&mut logged, &batch, AwaitOutcome::Cancelled);
        let results = completed_results(&entries);
        let result = results["call_0"];
        assert_eq!(result.status, ToolCallStatus::Cancelled);
        assert_eq!(result.error_ref, Some(crate::cancelled_tool_result_ref()));
        assert_eq!(
            result.model_visible_context_entries[0].content.content_ref,
            crate::cancelled_tool_result_ref()
        );
        assert_eq!(
            logged.drive.state().promises.promises[&promise_id].status,
            PromiseStatus::Cancelled
        );
        logged.assert_replays(|_| {});
    }

    /// `decision` answered `call_m` in the first batch; the next turn calls the same
    /// id again, and its dispatch must carry no decision.
    fn reused_native_call_id_after(
        decision: crate::InteractionAction,
    ) -> (LoggedDrive, ToolInvocationBatchRequest) {
        let (mut logged, first) = runtime_approval_parked();
        logged.admit(CoreAgentCommand::RespondInteraction(
            crate::InteractionResponseCommand {
                interaction_id: crate::InteractionId::new("interaction_1"),
                action: decision,
                note: None,
                responded_by: None,
                values: Default::default(),
                delivery: None,
                response: None,
            },
        ));
        // The same batch keeps its decision across the re-dispatch.
        let redispatch = logged.until_tools();
        assert_eq!(redispatch.batch_id, first.batch_id);
        assert_eq!(
            injected_decision(&redispatch.calls[0]),
            Some(decision == crate::InteractionAction::Accept)
        );
        let done = logged
            .drive
            .resume_tool_call(
                redispatch.batch_id,
                per_call_result(
                    &redispatch.calls[0].call_id,
                    ToolCallStatus::Succeeded,
                    Vec::new(),
                ),
                72,
            )
            .expect("decided call");
        logged.commit(done);
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_m", "mcp_echo__hello")],
        ));
        let second = logged.until_tools();
        assert_ne!(second.batch_id, first.batch_id);
        (logged, second)
    }

    #[test]
    fn a_later_batch_reusing_a_native_call_id_asks_for_its_own_decision() {
        for decision in [
            crate::InteractionAction::Accept,
            crate::InteractionAction::Decline,
        ] {
            let (mut logged, second) = reused_native_call_id_after(decision);
            assert_eq!(injected_decision(&second.calls[0]), None);
            // The same call id asks again, and the reducer takes the new request.
            let parked = logged
                .drive
                .request_runtime_mcp_approvals(
                    second.batch_id,
                    vec![runtime_mcp_approval(&second.calls[0].call_id)],
                    73,
                )
                .expect("the reused id parks again");
            logged.commit(parked);
            let run = logged.drive.state().runs.active.as_ref().expect("active");
            assert_eq!(run.status, RunStatus::Parked);
            assert_eq!(run.open_interactions().count(), 1);
            logged.assert_replays(|_| {});
        }
    }

    fn approve_only_approval(logged: &mut LoggedDrive, _run_id: RunId) {
        logged.admit(CoreAgentCommand::RespondInteraction(
            crate::InteractionResponseCommand {
                interaction_id: crate::InteractionId::new("interaction_1"),
                action: crate::InteractionAction::Accept,
                note: None,
                responded_by: None,
                values: Default::default(),
                delivery: None,
                response: None,
            },
        ));
    }

    #[test]
    fn a_redispatch_after_approval_numbers_above_promises_already_minted() {
        let (mut logged, first) = mixed_dispatch(&[
            "tool_a",
            crate::SLEEP_TOOL_ID,
            "mcp_echo__hello",
            crate::SLEEP_TOOL_ID,
        ]);
        let done = logged
            .drive
            .resume_tool_call(
                first.batch_id,
                per_call_result(
                    &first.calls[0].call_id,
                    ToolCallStatus::Succeeded,
                    Vec::new(),
                ),
                70,
            )
            .expect("first call");
        logged.commit(done);
        let sleep = first
            .call_request(1, Default::default())
            .expect("first sleep");
        let minted = logged
            .drive
            .resume_tool_call(first.batch_id, timer_result(&sleep), 71)
            .expect("first sleep result");
        logged.commit(minted);
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                first.batch_id,
                vec![runtime_mcp_approval(&first.calls[2].call_id)],
                72,
            )
            .expect("park");
        logged.commit(parked);
        approve_only_approval(&mut logged, first.run_id);

        let second = logged.until_tools();
        assert_eq!(pending_call_ids(&second), ["call_2", "call_3"]);
        assert_eq!(second.promise_id_base, sleep.promise_id_base + 1);
        let approved = logged
            .drive
            .resume_tool_call(
                second.batch_id,
                per_call_result(
                    &second.calls[0].call_id,
                    ToolCallStatus::Succeeded,
                    Vec::new(),
                ),
                73,
            )
            .expect("approved call");
        logged.commit(approved);
        let last_sleep = second
            .call_request(1, Default::default())
            .expect("last sleep");
        let minted = logged
            .drive
            .resume_tool_call(second.batch_id, timer_result(&last_sleep), 74)
            .expect("a second promise does not collide with the first");
        logged.commit(minted);

        let promises = &logged.drive.state().promises.promises;
        assert!(promises.contains_key(&PromiseId::from_number(sleep.promise_id_base)));
        assert!(promises.contains_key(&PromiseId::from_number(last_sleep.promise_id_base)));
        logged.assert_replays(|_| {});
    }

    #[test]
    fn workflow_tools_dispatched_after_per_call_siblings_number_above_them() {
        let (mut logged, first) = mixed_dispatch(&[crate::SLEEP_TOOL_ID, "agent_delegate"]);
        let sleep = first.call_request(0, Default::default()).expect("sleep");
        let minted = logged
            .drive
            .resume_tool_call(first.batch_id, timer_result(&sleep), 70)
            .expect("sleep result");
        logged.commit(minted);

        let residue = logged.until_tools();
        assert_eq!(pending_call_ids(&residue), ["call_1"]);
        assert_eq!(residue.promise_id_base, sleep.promise_id_base + 1);
        let spawned = PromiseId::from_number(residue.promise_id_base);
        let result = invoked_result(&residue, &residue.calls[0], &spawned);
        let action = logged
            .drive
            .resume_tool_call(residue.batch_id, result, 71)
            .expect("a workflow tool commits beside an earlier promise");
        logged.commit(action);
        assert!(
            logged
                .drive
                .state()
                .promises
                .promises
                .contains_key(&spawned)
        );
        logged.assert_replays(|_| {});
    }

    /// The joined call only suspends the batch once it commits, and that happens
    /// after the decision, so the two suspensions never have to coexist.
    #[test]
    fn a_joined_call_beside_a_gated_call_waits_for_the_decision_and_then_parks_the_batch() {
        let (mut logged, first) = mixed_dispatch(&["agent_run", "mcp_echo__hello"]);
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                first.batch_id,
                vec![runtime_mcp_approval(&first.calls[1].call_id)],
                70,
            )
            .expect("park");
        logged.commit(parked);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        approve_only_approval(&mut logged, first.run_id);

        let second = logged.until_tools();
        assert_eq!(pending_call_ids(&second), ["call_0", "call_1"]);
        let approved = logged
            .drive
            .resume_tool_call(
                second.batch_id,
                per_call_result(
                    &second.calls[1].call_id,
                    ToolCallStatus::Succeeded,
                    Vec::new(),
                ),
                71,
            )
            .expect("approved call");
        logged.commit(approved);

        let residue = logged.until_tools();
        assert_eq!(pending_call_ids(&residue), ["call_0"]);
        let joined = PromiseId::from_number(residue.promise_id_base);
        let result = invoked_result(&residue, &residue.calls[0], &joined);
        let action = logged
            .drive
            .resume_tool_call(residue.batch_id, result, 72)
            .expect("joined result");
        let entries = logged.commit(action);
        assert!(
            event_kinds(&entries)
                .iter()
                .any(|kind| kind == crate::event_kind::TOOL_BATCH_PARKED)
        );
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.status, RunStatus::Parked);
        assert!(run.open_interactions().next().is_none());
        logged.assert_replays(|_| {});
    }

    /// Only calls in one window park together, so a gated call behind an exclusive
    /// sibling parks on a later dispatch of the same batch.
    #[test]
    fn a_later_dispatch_of_a_batch_can_park_again() {
        let (mut logged, first) = mixed_dispatch(&["mcp_echo__hello", "tool_a", "mcp_echo__hello"]);
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                first.batch_id,
                vec![runtime_mcp_approval(&first.calls[0].call_id)],
                70,
            )
            .expect("first park");
        logged.commit(parked);
        approve_only_approval(&mut logged, first.run_id);

        let second = logged.until_tools();
        assert_eq!(pending_call_ids(&second), ["call_0", "call_1", "call_2"]);
        assert_eq!(injected_decision(&second.calls[0]), Some(true));
        assert_eq!(injected_decision(&second.calls[2]), None);
        for call in &second.calls[..2] {
            let result = logged
                .drive
                .resume_tool_call(
                    second.batch_id,
                    per_call_result(&call.call_id, ToolCallStatus::Succeeded, Vec::new()),
                    71,
                )
                .expect("call before the second park");
            logged.commit(result);
        }
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                second.batch_id,
                vec![runtime_mcp_approval(&second.calls[2].call_id)],
                72,
            )
            .expect("second park");
        logged.commit(parked);
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.status, RunStatus::Parked);
        logged.admit(CoreAgentCommand::RespondInteraction(
            crate::InteractionResponseCommand {
                interaction_id: crate::InteractionId::new("interaction_2"),
                action: crate::InteractionAction::Accept,
                note: None,
                responded_by: None,
                values: Default::default(),
                delivery: None,
                response: None,
            },
        ));

        let third = logged.until_tools();
        assert_eq!(pending_call_ids(&third), ["call_2"]);
        assert_eq!(injected_decision(&third.calls[0]), Some(true));
        let last = logged
            .drive
            .resume_tool_call(
                third.batch_id,
                per_call_result(
                    &third.calls[0].call_id,
                    ToolCallStatus::Succeeded,
                    Vec::new(),
                ),
                73,
            )
            .expect("last call");
        logged.commit(last);
        logged.until_generate();
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_finished_run_keeps_the_name_of_its_media_and_drops_other_previews() {
        let mut logged = LoggedDrive::open(completions_config(), &[]);
        let image = ContextEntryInput {
            preview: Some("[image: chart.png]".to_owned()),
            content: crate::ContentRef {
                content_ref: BlobRef::from_bytes(b"png-bytes"),
                media_type: Some("image/png".to_owned()),
                provider_kind: None,
            },
            ..message_input(ContextMessageRole::User, BlobRef::from_bytes(b"png-bytes"))
        };
        let text = ContextEntryInput {
            preview: Some("some text".to_owned()),
            ..message_input(ContextMessageRole::User, BlobRef::from_bytes(b"text"))
        };
        logged.admit(CoreAgentCommand::RequestRun(RunRequestCommand {
            requested_by: None,
            notify_on_terminal: Vec::new(),
            submission_id: None,
            source: RunRequestSource::Input {
                input: vec![image, text],
            },
            run_config: RunConfig::default(),
            model_facts: Default::default(),
        }));
        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        logged.pump();
        let input = logged.last_run().source.input();
        assert_eq!(input[0].preview.as_deref(), Some("[image: chart.png]"));
        assert_eq!(input[1].preview, None);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_response_that_lost_the_race_says_the_interaction_is_already_settled() {
        let (mut logged, _batch) = runtime_approval_parked();
        let decide = |decision| {
            CoreAgentCommand::RespondInteraction(crate::InteractionResponseCommand {
                interaction_id: crate::InteractionId::new("interaction_1"),
                action: decision,
                note: None,
                responded_by: None,
                values: Default::default(),
                delivery: None,
                response: None,
            })
        };
        logged.admit(decide(crate::InteractionAction::Decline));
        let error = logged
            .drive
            .admit_command(decide(crate::InteractionAction::Accept), 90)
            .expect_err("first decision wins");
        let CoreAgentDriveError::Command(CommandError::Rejected(rejection)) = error else {
            panic!("expected a rejection, got {error:?}");
        };
        assert_eq!(
            rejection.kind,
            CommandRejectionKind::InteractionAlreadySettled
        );
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_steering_retry_lands_once_and_its_id_cannot_carry_other_input() {
        let mut logged = LoggedDrive::open(completions_config(), &[]);
        logged.request_run(b"first");
        let request = logged.until_generate();
        let steer = |text: &[u8]| CoreAgentCommand::RequestRunSteering {
            submission_id: crate::SubmissionId::new("delivery-1"),
            requested_by: None,
            run_id: request.run_id,
            input: user_input(BlobRef::from_bytes(text)),
        };
        assert_eq!(logged.admit(steer(b"once")).len(), 1);
        let retried = logged
            .drive
            .admit_command(steer(b"once"), 90)
            .expect("a retry is a no-op");
        assert!(matches!(retried, CoreAgentAction::Idle));
        let error = logged
            .drive
            .admit_command(steer(b"other"), 90)
            .expect_err("an id names one input");
        let CoreAgentDriveError::Command(CommandError::Rejected(rejection)) = error else {
            panic!("expected a rejection, got {error:?}");
        };
        assert_eq!(rejection.kind, CommandRejectionKind::DuplicateSubmission);
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.steering.len(), 1);
        assert_eq!(
            run.steering_for_submission(&crate::SubmissionId::new("delivery-1"))
                .expect("found by its id")
                .steering_id,
            crate::SteeringId::new(1)
        );
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_manual_compaction_keeps_how_it_ended_for_its_waiter() {
        let mut logged = LoggedDrive::open(completions_config(), &[]);
        logged.admit(CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key: ContextEntryKey::new("note"),
            entry: message_input(ContextMessageRole::User, BlobRef::from_bytes(b"note")),
        });
        for (status, failure_ref) in [
            (
                ContextCompactionStatus::Failed,
                Some(BlobRef::from_bytes(b"the provider refused")),
            ),
            (ContextCompactionStatus::Failed, None),
        ] {
            logged.admit(CoreAgentCommand::CompactContext);
            let CoreAgentAction::CompactContext { .. } = logged.pump() else {
                panic!("expected the compaction task");
            };
            let finished = logged
                .drive
                .resume_context_compaction(
                    ContextCompactionResult {
                        usage: None,
                        calls: 0,
                        session_id: logged.drive.session_id().clone(),
                        context_revision: logged.drive.state().context.revision,
                        status,
                        failure_ref: failure_ref.clone(),
                        context_entries: Vec::new(),
                    },
                    90,
                )
                .expect("finish");
            logged.commit(finished);
            let compaction = &logged.drive.state().context.compaction;
            let outcome = compaction.last_manual_outcome.as_ref().expect("outcome");
            assert_eq!(outcome.status, status);
            assert_eq!(outcome.failure_ref, failure_ref);
            assert_eq!(outcome.revision, logged.drive.state().context.revision);
        }
        logged.assert_replays(|_| {});
    }

    #[test]
    fn the_last_decision_records_that_the_run_left_its_approval_park() {
        let (mut logged, batch) = runtime_approval_parked();
        let entries = logged.admit(CoreAgentCommand::RespondInteraction(
            crate::InteractionResponseCommand {
                interaction_id: crate::InteractionId::new("interaction_1"),
                action: crate::InteractionAction::Accept,
                note: None,
                responded_by: None,
                values: Default::default(),
                delivery: None,
                response: None,
            },
        ));
        assert_eq!(
            event_kinds(&entries),
            [
                crate::event_kind::INTERACTION_RESPONDED,
                crate::event_kind::INTERACTION_RUN_UNPARKED
            ]
        );
        for entry in &entries {
            assert_eq!(entry.joins.run_id, Some(batch.run_id), "{:?}", entry.event);
        }
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.status, RunStatus::Running);
        // The approved call re-dispatches with no further event, which is why
        // stored activity needs this one.
        assert_eq!(logged.until_tools().batch_id, batch.batch_id);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_decision_leaves_a_run_parked_while_its_batch_is_parked() {
        let mut logged = LoggedDrive::open(config(), &["await"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        let mut turn = tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_wait", "await")],
        );
        turn.facts.approval_requests = vec![hosted_approval_request()];
        logged.resume(turn);
        let batch = logged.until_tools();
        insert_wait_promise(&mut logged.drive, batch.run_id);
        park_indefinitely(&mut logged, &batch);
        logged.steer(batch.run_id, b"steer");
        assert_eq!(await_wake(logged.drive.state(), u64::MAX), None);

        let entries = logged.admit(hosted_approval_decision(batch.run_id));
        assert!(
            !event_kinds(&entries)
                .iter()
                .any(|kind| kind == crate::event_kind::INTERACTION_RUN_UNPARKED),
            "the batch still holds the run: {entries:?}"
        );
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.status, RunStatus::Parked);
        assert!(run.parked_tool_batch.is_some());

        assert_eq!(
            await_wake(logged.drive.state(), 91),
            Some(AwaitOutcome::Interrupted)
        );
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_eq!(
            context_kinds(&logged.drive)
                .iter()
                .filter(|kind| *kind == "User")
                .count(),
            1,
            "steering waits for the interrupted result"
        );

        let resumed = logged
            .drive
            .admit_command(
                unpark_tool_batch_command_with_claim(&batch, AwaitOutcome::Interrupted),
                92,
            )
            .expect("resume");
        logged.commit(resumed);
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.status, RunStatus::Running);
        logged.assert_replays(|replayed| insert_wait_promise(replayed, batch.run_id));
    }

    #[test]
    fn force_close_ends_pending_approvals_in_the_log() {
        let (mut logged, batch) = runtime_approval_parked();
        let entries = logged.admit(CoreAgentCommand::CloseSession { force: true });
        assert_eq!(
            event_kinds(&entries),
            [
                crate::event_kind::INTERACTION_EXPIRED,
                crate::event_kind::RUN_FORCE_CANCELLED,
                crate::event_kind::LIFECYCLE_CLOSED,
            ]
        );
        assert_eq!(logged.last_run().run_id, batch.run_id);
        logged.assert_replays(|_| {});
    }

    fn compaction_config() -> SessionConfig {
        standalone_compaction_config(None, Some(256))
    }

    /// A manual compaction admitted between a tool-call turn and its batch waits
    /// for the batch. Planning over the open call would either fail and lose the
    /// request or orphan the result that arrives after it.
    #[test]
    fn manual_compaction_between_a_tool_turn_and_its_batch_waits_for_the_batch() {
        // The first turn, the second turn, and the first call of a later run.
        for (earlier_turns, earlier_runs) in [(0, 0), (1, 0), (0, 1)] {
            let mut logged = LoggedDrive::open(compaction_config(), &["tool_a"]);
            for run in 0..earlier_runs {
                logged.request_run(format!("run {run}").as_bytes());
                let request = logged.until_generate();
                logged.resume(final_turn(&request));
                assert!(matches!(logged.pump(), CoreAgentAction::Idle));
            }
            logged.request_run(b"input");
            for turn in 0..earlier_turns {
                let request = logged.until_generate();
                let call = observed_call(&format!("call_early_{turn}"), "tool_a");
                logged.resume(tool_call_turn(&request, LlmFinish::ToolCalls, vec![call]));
                let batch = logged.until_tools();
                let results = completed_tool_result(&batch);
                let action = logged.drive.resume_tool_batch(results, 72).expect("resume");
                logged.commit(action);
            }
            let request = logged.until_generate();
            logged.resume(tool_call_turn(
                &request,
                LlmFinish::ToolCalls,
                vec![observed_call("call_open", "tool_a")],
            ));

            logged.admit(CoreAgentCommand::CompactContext);
            assert!(logged.drive.state().context.compaction.is_queued());

            let batch = logged.until_tools();
            let results = completed_tool_result(&batch);
            let action = logged.drive.resume_tool_batch(results, 80).expect("resume");
            logged.commit(action);

            let CoreAgentAction::CompactContext { request } = logged.pump() else {
                panic!("the queued compaction flushes once the batch is done");
            };
            assert_tool_calls_answered(&request.request.context.entries);
            logged.assert_replays(|_| {});
        }
    }

    /// Cancel and compact landing in one drain before a first run's input enters
    /// context leave only the keyed note to cover, and removing it empties the plan.
    fn queued_compaction_with_nothing_left_to_cover() -> LoggedDrive {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        logged.admit(CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key: ContextEntryKey::new("note"),
            entry: message_input(ContextMessageRole::User, BlobRef::from_bytes(b"note")),
        });
        logged.request_run(b"input");
        let started = logged.drive.next_action_unbounded(55).expect("start");
        logged.commit(started);
        let run_id = logged.drive.state().runs.active.as_ref().unwrap().run_id;
        logged.admit(CoreAgentCommand::CancelRun {
            run_id,
            requested_by: None,
        });
        logged.admit(CoreAgentCommand::CompactContext);
        assert!(logged.drive.state().context.compaction.is_queued());
        logged.admit(CoreAgentCommand::RemoveContext {
            expected_revision: None,
            key: ContextEntryKey::new("note"),
        });
        logged
    }

    #[test]
    fn a_queued_compaction_with_nothing_left_to_cover_finishes_failed() {
        let mut logged = queued_compaction_with_nothing_left_to_cover();
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        let compaction = &logged.drive.state().context.compaction;
        assert!(!compaction.is_queued() && !compaction.is_pending());
        // The manual stamp is what `session/context/compact` waits on.
        assert_eq!(
            compaction
                .last_manual_outcome
                .as_ref()
                .map(|outcome| outcome.revision),
            Some(logged.drive.state().context.revision)
        );
        assert_eq!(logged.last_run().status, RunStatus::Cancelled);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn force_close_ends_a_pending_or_queued_compaction() {
        let mut pending = LoggedDrive::open(compaction_config(), &[]);
        pending.admit(CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key: ContextEntryKey::new("note"),
            entry: message_input(ContextMessageRole::User, BlobRef::from_bytes(b"note")),
        });
        pending.admit(CoreAgentCommand::CompactContext);
        assert!(pending.drive.state().context.compaction.is_pending());
        let mut queued = queued_compaction_with_nothing_left_to_cover();

        for logged in [&mut pending, &mut queued] {
            let entries = logged.admit(CoreAgentCommand::CloseSession { force: true });
            assert_eq!(
                event_kinds(&entries)[0],
                crate::event_kind::CONTEXT_COMPACTION_FINISHED
            );
            let state = logged.drive.state();
            assert!(
                !state.context.compaction.is_pending() && !state.context.compaction.is_queued()
            );
            assert!(matches!(
                logged.drive.next_action_unbounded(70).expect("next action"),
                CoreAgentAction::Closed
            ));
            logged.assert_replays(|_| {});
        }
    }

    #[test]
    fn a_closed_session_is_never_asked_to_compact() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        logged.admit(CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key: ContextEntryKey::new("note"),
            entry: message_input(ContextMessageRole::User, BlobRef::from_bytes(b"note")),
        });
        logged.admit(CoreAgentCommand::CompactContext);
        let mut state = logged.drive.state().clone();
        assert!(
            next_context_compaction_request(logged.drive.session_id(), &state)
                .expect("request")
                .is_some()
        );
        state.lifecycle.status = CoreAgentStatus::Closed;
        assert!(
            next_context_compaction_request(logged.drive.session_id(), &state)
                .expect("no request")
                .is_none()
        );
    }

    fn steering_in_context(drive: &CoreAgentDrive) -> usize {
        drive
            .state()
            .context
            .entries
            .iter()
            .filter(|entry| matches!(entry.source, ContextEntrySource::Steering { .. }))
            .count()
    }

    fn turns_started(log: &[CoreAgentEntry]) -> usize {
        log.iter()
            .filter(|entry| matches!(entry.event, CoreAgentEvent::Turn(TurnEvent::Started { .. })))
            .count()
    }

    #[test]
    fn a_failed_turn_writes_accepted_steering_down_without_another_turn() {
        for (status, finish, expected) in [
            (
                LlmGenerationStatus::Failed,
                LlmFinish::Failed,
                RunFailureKind::ModelFailure,
            ),
            (
                LlmGenerationStatus::Rejected,
                LlmFinish::Failed,
                RunFailureKind::RequestRejected,
            ),
            // Adapters report truncation and filtering as failed; the finish names
            // the cause either way.
            (
                LlmGenerationStatus::Failed,
                LlmFinish::Length,
                RunFailureKind::OutputTruncated,
            ),
            (
                LlmGenerationStatus::Succeeded,
                LlmFinish::Length,
                RunFailureKind::OutputTruncated,
            ),
            (
                LlmGenerationStatus::Failed,
                LlmFinish::ContentFilter,
                RunFailureKind::ContentFiltered,
            ),
            (
                LlmGenerationStatus::Succeeded,
                LlmFinish::ContentFilter,
                RunFailureKind::ContentFiltered,
            ),
            // A cancel nobody asked for is the provider's failure, so run status
            // alone says whether someone cancelled.
            (
                LlmGenerationStatus::Cancelled,
                LlmFinish::Cancelled,
                RunFailureKind::ModelFailure,
            ),
            (
                LlmGenerationStatus::Succeeded,
                LlmFinish::Cancelled,
                RunFailureKind::ModelFailure,
            ),
        ] {
            let mut logged = LoggedDrive::open(config(), &[]);
            logged.request_run(b"input");
            let request = logged.until_generate();
            logged.steer(request.run_id, b"a correction");
            logged.resume(generation_result(
                &request,
                status,
                finish,
                Vec::new(),
                Vec::new(),
            ));

            assert!(matches!(logged.pump(), CoreAgentAction::Idle));
            assert_eq!(turns_started(&logged.log), 1, "no farewell turn");
            assert_eq!(logged.last_run().status, RunStatus::Failed);
            let failure = logged.last_run().failure.as_ref().expect("failure");
            assert_eq!(failure.kind, expected);
            assert!(failure.message_ref.is_some(), "{expected:?} has a message");
            assert_eq!(steering_in_context(&logged.drive), 1);
            logged.assert_replays(|_| {});

            logged.request_run(b"next");
            let next = logged.until_generate();
            assert!(
                openai_items(&next)
                    .iter()
                    .any(|entry| matches!(entry.source, ContextEntrySource::Steering { .. }))
            );
        }
    }

    fn limited_config(max_turns: u32) -> SessionConfig {
        let mut config = config();
        config.limits.max_turns = Some(max_turns);
        config
    }

    /// One model turn that calls a tool, and that call's result.
    fn tool_round(logged: &mut LoggedDrive, index: usize) {
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call(&format!("call_{index}"), "tool_a")],
        ));
        let batch = logged.until_tools();
        let action = logged
            .drive
            .resume_tool_batch(completed_tool_result(&batch), 80)
            .expect("resume batch");
        logged.commit(action);
    }

    fn assert_stopped_at_turn_limit(logged: &LoggedDrive) {
        let run = logged.last_run();
        assert_eq!(run.status, RunStatus::Failed);
        let failure = run.failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::LimitExceeded);
        assert_eq!(failure.message_ref, Some(crate::turn_limit_failure_ref()));
        assert_eq!(logged.drive.state().lifecycle.status, CoreAgentStatus::Open);
    }

    #[test]
    fn a_session_turn_limit_ends_the_run_once_its_tool_results_land() {
        let mut logged = LoggedDrive::open(limited_config(3), &["tool_a"]);
        logged.request_run(b"input");
        for index in 0..3 {
            tool_round(&mut logged, index);
        }
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_stopped_at_turn_limit(&logged);
        assert_eq!(turns_started(&logged.log), 3, "no final model turn");
        assert_tool_calls_answered(&logged.drive.state().context.entries);
        logged.assert_replays(|_| {});

        // The next run counts from zero and its request is one a provider accepts.
        logged.request_run(b"next");
        for index in 3..6 {
            tool_round(&mut logged, index);
        }
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_stopped_at_turn_limit(&logged);
        assert_eq!(turns_started(&logged.log), 6);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_run_turn_limit_wins_over_the_session_limit_in_both_directions() {
        for (session, run, expected) in [(2, 4, 4), (4, 2, 2)] {
            let mut logged = LoggedDrive::open(limited_config(session), &["tool_a"]);
            logged.admit(request_run_command(
                None,
                user_input(BlobRef::from_bytes(b"input")),
                RunConfig {
                    max_turns: Some(run),
                    ..run_config()
                },
            ));
            for index in 0..expected {
                tool_round(&mut logged, index);
            }
            assert!(matches!(logged.pump(), CoreAgentAction::Idle));
            assert_stopped_at_turn_limit(&logged);
            assert_eq!(turns_started(&logged.log), expected);
        }
    }

    #[test]
    fn a_session_with_no_turn_limit_keeps_running() {
        let mut logged = LoggedDrive::open(config(), &["tool_a"]);
        logged.request_run(b"input");
        for index in 0..40 {
            tool_round(&mut logged, index);
        }
        logged.until_generate();
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.status, RunStatus::Running);
        assert_eq!(run.turn_count, 41);
    }

    #[test]
    fn a_final_answer_on_the_last_allowed_turn_completes() {
        let mut logged = LoggedDrive::open(limited_config(2), &["tool_a"]);
        logged.request_run(b"input");
        tool_round(&mut logged, 0);
        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_eq!(logged.last_run().status, RunStatus::Completed);
        assert!(logged.last_run().failure.is_none());
        logged.assert_replays(|_| {});
    }

    /// Settled turn records can be dropped from reduced state, so the limit cannot
    /// be read off them.
    #[test]
    fn a_turn_limit_counts_turns_whose_records_are_gone() {
        let mut logged = LoggedDrive::open(limited_config(3), &["tool_a"]);
        logged.request_run(b"input");
        tool_round(&mut logged, 0);
        tool_round(&mut logged, 1);
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_2", "tool_a")],
        ));
        let batch = logged.until_tools();
        let mut state = logged.drive.state().clone();
        let run = state.runs.active.as_mut().expect("active");
        let latest = *run.turns.keys().next_back().expect("a turn");
        run.turns.retain(|turn_id, _| *turn_id == latest);
        let mut pruned = CoreAgentDrive::from_replayed(logged.drive.session_id().clone(), state);
        let action = pruned
            .resume_tool_batch(completed_tool_result(&batch), 80)
            .expect("resume batch");
        commit_action(&mut pruned, action);
        loop {
            match pruned.next_action_unbounded(90).expect("next") {
                action @ CoreAgentAction::AppendEvents { .. } => {
                    commit_action(&mut pruned, action);
                }
                CoreAgentAction::Idle => break,
                other => panic!("expected the run to end, got {other:?}"),
            }
        }
        let failure = pruned
            .state()
            .runs
            .finished
            .last()
            .unwrap()
            .failure
            .as_ref();
        assert_eq!(failure.unwrap().kind, RunFailureKind::LimitExceeded);
    }

    #[test]
    fn a_turn_limit_of_zero_is_refused_on_session_and_run() {
        let mut drive =
            CoreAgentDrive::from_replayed(SessionId::new("session"), CoreAgentState::new());
        let rejection = rejection_of(
            drive
                .admit_command(
                    CoreAgentCommand::OpenSession {
                        config: limited_config(0),
                    },
                    10,
                )
                .expect_err("zero refused at open"),
        );
        assert_eq!(rejection.kind, CommandRejectionKind::Invalid);

        let mut logged = LoggedDrive::open(config(), &[]);
        for command in [
            CoreAgentCommand::ReplaceSessionConfig {
                expected_revision: None,
                config: limited_config(0),
            },
            request_run_command(
                None,
                user_input(BlobRef::from_bytes(b"input")),
                RunConfig {
                    max_turns: Some(0),
                    ..run_config()
                },
            ),
        ] {
            let rejection = rejection_of(
                logged
                    .drive
                    .admit_command(command, 20)
                    .expect_err("zero refused"),
            );
            assert_eq!(rejection.kind, CommandRejectionKind::Invalid);
        }
    }

    /// Accepted steering outlives the limit: it is in context, no turn
    /// ran past the limit, and the next run's request carries it.
    fn assert_limit_kept_steering(logged: &mut LoggedDrive, turns: usize) {
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_stopped_at_turn_limit(logged);
        assert_eq!(turns_started(&logged.log), turns, "no farewell turn");
        assert_eq!(steering_in_context(&logged.drive), 1);
        logged.assert_replays(|_| {});
        logged.request_run(b"next");
        let next = logged.until_generate();
        assert!(
            openai_items(&next)
                .iter()
                .any(|entry| matches!(entry.source, ContextEntrySource::Steering { .. }))
        );
    }

    #[test]
    fn a_turn_limit_writes_steering_down_first_on_a_tool_turn() {
        let mut logged = LoggedDrive::open(limited_config(1), &["tool_a"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_0", "tool_a")],
        ));
        let batch = logged.until_tools();
        let action = logged
            .drive
            .resume_tool_batch(completed_tool_result(&batch), 80)
            .expect("resume batch");
        logged.commit(action);
        assert_limit_kept_steering(&mut logged, 1);
    }

    /// Steering normally earns a final answer one more turn. With none left the run
    /// says so instead of completing as if the steering had been heard.
    #[test]
    fn steering_on_a_final_answer_with_no_turn_left_fails_at_the_limit() {
        let mut logged = LoggedDrive::open(limited_config(1), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        logged.resume(final_turn(&request));
        assert_limit_kept_steering(&mut logged, 1);
    }

    #[test]
    fn an_overflow_with_no_turn_left_fails_at_the_limit_without_compacting() {
        let mut config = compaction_config();
        config.limits.max_turns = Some(1);
        let mut logged = LoggedDrive::open(config, &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        logged.resume(overflow_result(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert!(
            !logged.log.iter().any(|entry| matches!(
                entry.event,
                CoreAgentEvent::Context(ContextEvent::CompactionRequested { .. })
            )),
            "{:?}",
            event_kinds(&logged.log)
        );
        assert_stopped_at_turn_limit(&logged);
        assert_eq!(steering_in_context(&logged.drive), 1);
        logged.assert_replays(|_| {});
        logged.request_run(b"next");
        let next = logged.until_generate();
        assert!(
            openai_items(&next)
                .iter()
                .any(|entry| matches!(entry.source, ContextEntrySource::Steering { .. }))
        );
    }

    /// A pending approval still gets its decision, then the run ends where the next
    /// turn would have started. The decision stays in context, so the next run's
    /// request carries it to the provider.
    #[test]
    fn a_turn_limit_waits_for_an_approval_decision() {
        let mut logged = LoggedDrive::open(limited_config(1), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        let mut result = generation_result(
            &request,
            LlmGenerationStatus::Succeeded,
            LlmFinish::ToolCalls,
            Vec::new(),
            Vec::new(),
        );
        result.facts.approval_requests = vec![hosted_approval_request()];
        logged.resume(result);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.status, RunStatus::Parked);

        let entries = logged.admit(hosted_approval_decision(request.run_id));
        assert_eq!(
            event_kinds(&entries),
            [
                crate::event_kind::INTERACTION_RESPONDED,
                crate::event_kind::INTERACTION_RUN_UNPARKED,
                crate::event_kind::CONTEXT_ENTRIES_APPLIED,
            ]
        );
        for entry in &entries {
            assert_eq!(
                entry.joins.run_id,
                Some(request.run_id),
                "{:?}",
                entry.event
            );
        }
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_stopped_at_turn_limit(&logged);
        assert_eq!(turns_started(&logged.log), 1);
        logged.assert_replays(|_| {});

        logged.request_run(b"next");
        let next = logged.until_generate();
        assert!(openai_items(&next).iter().any(|entry| matches!(
            entry.kind,
            ContextEntryKind::McpApprovalResponse { approve: true, .. }
        )));
    }

    /// A call waiting on approval belongs to the turn that is already spent, so it
    /// still runs and gets its result before the limit ends the run.
    #[test]
    fn a_turn_limit_lets_an_approved_runtime_call_finish() {
        let mut logged = LoggedDrive::open(limited_config(1), &[]);
        let mcp = runtime_inject_mcp_tool("mcp_echo", crate::RemoteMcpApprovalPolicy::Always);
        logged.admit(CoreAgentCommand::ReplaceTools {
            expected_revision: None,
            tools: BTreeMap::from([(mcp.id.clone(), mcp)]),
        });
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_m", "mcp_echo__hello")],
        ));
        let batch = logged.until_tools();
        let parked = logged
            .drive
            .request_runtime_mcp_approvals(
                batch.batch_id,
                vec![runtime_mcp_approval(&batch.calls[0].call_id)],
                75,
            )
            .expect("park");
        logged.commit(parked);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.status, RunStatus::Parked);

        logged.admit(CoreAgentCommand::RespondInteraction(
            crate::InteractionResponseCommand {
                interaction_id: crate::InteractionId::new("interaction_1"),
                action: crate::InteractionAction::Accept,
                note: None,
                responded_by: None,
                values: Default::default(),
                delivery: None,
                response: None,
            },
        ));
        let redispatch = logged.until_tools();
        assert_eq!(injected_decision(&redispatch.calls[0]), Some(true));
        let action = logged
            .drive
            .resume_tool_batch(completed_tool_result(&redispatch), 80)
            .expect("resume batch");
        logged.commit(action);

        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_stopped_at_turn_limit(&logged);
        assert_eq!(turns_started(&logged.log), 1);
        assert_tool_calls_answered(&logged.drive.state().context.entries);
        logged.assert_replays(|_| {});
    }

    /// A run's message is the adapter's when it sent one. The engine's constants
    /// are for a result that came without one, so none falls back to the kind's name.
    #[test]
    fn a_failed_turn_keeps_the_adapters_message_and_has_one_without_it() {
        for (status, finish, kind, fallback) in [
            (
                LlmGenerationStatus::Failed,
                LlmFinish::Failed,
                RunFailureKind::ModelFailure,
                crate::llm_runtime_boundary_failure_ref(),
            ),
            (
                LlmGenerationStatus::Rejected,
                LlmFinish::Failed,
                RunFailureKind::RequestRejected,
                crate::llm_runtime_boundary_failure_ref(),
            ),
            (
                LlmGenerationStatus::Failed,
                LlmFinish::Length,
                RunFailureKind::OutputTruncated,
                crate::output_truncated_failure_ref(),
            ),
            (
                LlmGenerationStatus::Failed,
                LlmFinish::ContentFilter,
                RunFailureKind::ContentFiltered,
                crate::content_filtered_failure_ref(),
            ),
        ] {
            let adapter = BlobRef::from_bytes(b"the adapter's words");
            for (failure_ref, expected) in [
                (Some(adapter.clone()), adapter.clone()),
                (None, fallback.clone()),
            ] {
                let mut logged = LoggedDrive::open(config(), &[]);
                logged.request_run(b"input");
                let request = logged.until_generate();
                let mut result = generation_result(
                    &request,
                    status.clone(),
                    finish.clone(),
                    Vec::new(),
                    Vec::new(),
                );
                result.failure_ref = failure_ref;
                logged.resume(result);
                assert!(matches!(logged.pump(), CoreAgentAction::Idle));
                let failure = logged.last_run().failure.as_ref().expect("failure");
                assert_eq!(failure.kind, kind);
                assert_eq!(failure.message_ref.as_ref(), Some(&expected));
            }
        }
    }

    #[test]
    fn a_provider_cancel_of_an_active_run_says_so_and_a_requested_cancel_stays_cancelled() {
        let cancelled = |request: &LlmGenerationRequest| {
            generation_result(
                request,
                LlmGenerationStatus::Cancelled,
                LlmFinish::Cancelled,
                Vec::new(),
                Vec::new(),
            )
        };
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(cancelled(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        let run = logged.last_run();
        assert_eq!(run.status, RunStatus::Failed);
        let failure = run.failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::ModelFailure);
        assert_eq!(
            failure.message_ref,
            Some(crate::provider_cancelled_failure_ref())
        );
        logged.assert_replays(|_| {});

        logged.request_run(b"next");
        let request = logged.until_generate();
        logged.admit(CoreAgentCommand::CancelRun {
            run_id: request.run_id,
            requested_by: None,
        });
        logged.resume(cancelled(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        let run = logged.last_run();
        assert_eq!(run.status, RunStatus::Cancelled);
        assert!(run.failure.is_none());
        logged.assert_replays(|_| {});
    }

    #[test]
    fn cancelling_a_run_still_drops_its_unseen_steering() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        logged.admit(CoreAgentCommand::CancelRun {
            run_id: request.run_id,
            requested_by: None,
        });
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_eq!(logged.last_run().status, RunStatus::Cancelled);
        assert_eq!(steering_in_context(&logged.drive), 0);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_failed_overflow_compaction_writes_accepted_steering_down_before_failing() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        logged.request_run(b"earlier");
        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        logged.resume(overflow_result(&request));
        let CoreAgentAction::CompactContext {
            request: compaction,
        } = logged.pump()
        else {
            panic!("overflow asks for compaction");
        };
        let failure_ref = BlobRef::from_bytes(b"compaction failed");
        let failed = logged
            .drive
            .resume_context_compaction(
                ContextCompactionResult {
                    usage: None,
                    calls: 1,
                    session_id: compaction.session_id,
                    context_revision: compaction.request.context.context_revision,
                    status: ContextCompactionStatus::Failed,
                    failure_ref: Some(failure_ref.clone()),
                    context_entries: Vec::new(),
                },
                80,
            )
            .expect("resume compaction");
        logged.commit(failed);

        let failure = logged.last_run().failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::ContextFailure);
        assert_eq!(failure.message_ref, Some(failure_ref));
        assert_eq!(steering_in_context(&logged.drive), 1);
        logged.assert_replays(|_| {});
    }

    /// The provider refuses every generation and compaction cannot get under its window.
    fn overflow_until_idle(logged: &mut LoggedDrive) {
        loop {
            match logged.pump() {
                CoreAgentAction::GenerateLlm { request } => {
                    logged.resume(overflow_result(&request));
                }
                CoreAgentAction::CompactContext { request } => {
                    finish_compaction(logged, &request, ContextCompactionStatus::Failed);
                }
                CoreAgentAction::Idle => return,
                other => panic!("unexpected action {other:?}"),
            }
        }
    }

    /// An entry no window can hold stays active and fails each run, so the compaction
    /// failure tells the operator which one to replace. That repair has to work.
    #[test]
    fn an_input_that_never_fits_fails_each_run_until_it_is_replaced_by_id() {
        let huge = BlobRef::from_bytes(b"huge");
        let huge_entry = |entries: &[ContextEntry]| {
            entries
                .iter()
                .find(|entry| entry.content.content_ref == huge)
                .map(|entry| entry.entry_id)
        };
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        logged.request_run(b"huge");
        overflow_until_idle(&mut logged);
        let failure = logged.last_run().failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::ContextFailure);

        logged.request_run(b"a short follow-up");
        let request = logged.until_generate();
        assert!(huge_entry(&request.request.context.entries).is_some());
        logged.resume(overflow_result(&request));
        overflow_until_idle(&mut logged);
        let failure = logged.last_run().failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::ContextFailure);

        let id = huge_entry(&logged.drive.state().context.entries).expect("still active");
        let replacement = user_input(BlobRef::from_bytes(b"[removed]")).remove(0);
        let replaced =
            replace_entries(&mut logged.drive, vec![(id, replacement)], 70).expect("replace by id");
        logged.commit(replaced);

        logged.request_run(b"after the repair");
        let request = logged.until_generate();
        assert_eq!(huge_entry(&request.request.context.entries), None);
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_eq!(logged.last_run().status, RunStatus::Completed);
        logged.assert_replays(|_| {});
    }

    fn overflow_without_message(request: &LlmGenerationRequest) -> LlmGenerationResult {
        LlmGenerationResult {
            failure_ref: None,
            ..overflow_result(request)
        }
    }

    fn assert_context_limit_message(logged: &LoggedDrive) {
        let failure = logged.last_run().failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::ContextFailure);
        assert_eq!(
            failure.message_ref,
            Some(crate::context_limit_failure_ref())
        );
    }

    #[test]
    fn an_overflow_with_no_message_and_compaction_off_says_what_happened() {
        let mut config = config();
        config.context.compaction = Some(CompactionPolicy::Disabled);
        let mut logged = LoggedDrive::open(config, &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(overflow_without_message(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_context_limit_message(&logged);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn an_overflow_with_no_message_after_recovery_runs_out_says_what_happened() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        logged.request_run(b"earlier");
        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        logged.request_run(b"input");
        let mut compactions = 0;
        loop {
            match logged.pump() {
                CoreAgentAction::GenerateLlm { request } => {
                    logged.resume(overflow_without_message(&request));
                }
                CoreAgentAction::CompactContext { request } => {
                    compactions += 1;
                    let action = logged
                        .drive
                        .resume_context_compaction(
                            ContextCompactionResult {
                                usage: None,
                                calls: 1,
                                session_id: request.session_id,
                                context_revision: request.request.context.context_revision,
                                status: ContextCompactionStatus::Succeeded,
                                failure_ref: None,
                                context_entries: vec![message_input(
                                    ContextMessageRole::User,
                                    BlobRef::from_bytes(b"summary"),
                                )],
                            },
                            80,
                        )
                        .expect("resume compaction");
                    logged.commit(action);
                }
                CoreAgentAction::Idle => break,
                other => panic!("unexpected action {other:?}"),
            }
        }
        assert_eq!(
            compactions,
            crate::core::components::context::MAX_CONTEXT_RECOVERY_ATTEMPTS
        );
        assert_context_limit_message(&logged);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn a_failed_overflow_compaction_with_no_message_says_what_happened() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        logged.request_run(b"earlier");
        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(overflow_without_message(&request));
        let CoreAgentAction::CompactContext { request } = logged.pump() else {
            panic!("overflow asks for compaction");
        };
        let failed = logged
            .drive
            .resume_context_compaction(
                ContextCompactionResult {
                    usage: None,
                    calls: 1,
                    session_id: request.session_id,
                    context_revision: request.request.context.context_revision,
                    status: ContextCompactionStatus::Failed,
                    failure_ref: None,
                    context_entries: Vec::new(),
                },
                80,
            )
            .expect("resume compaction");
        logged.commit(failed);
        assert_context_limit_message(&logged);
        logged.assert_replays(|_| {});
    }

    fn fail_run(run_id: RunId) -> CoreAgentCommand {
        CoreAgentCommand::FailRun {
            run_id,
            message_ref: BlobRef::from_bytes(b"the real reason"),
        }
    }

    /// The run ended as a normal failed run with the message, the session stayed
    /// open and replays, and its next run produces a request a provider accepts.
    fn assert_failed_run_leaves_a_working_session(
        logged: &mut LoggedDrive,
        seed: impl FnOnce(&mut CoreAgentDrive),
    ) -> LlmGenerationRequest {
        let run = logged.last_run();
        assert_eq!(run.status, RunStatus::Failed);
        let failure = run.failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::Internal);
        assert_eq!(
            failure.message_ref,
            Some(BlobRef::from_bytes(b"the real reason"))
        );
        assert!(logged.drive.state().runs.active.is_none());
        assert_eq!(logged.drive.state().lifecycle.status, CoreAgentStatus::Open);
        logged.assert_replays(seed);
        logged.request_run(b"next");
        let next = logged.until_generate();
        assert_tool_calls_answered(openai_items(&next));
        next
    }

    /// Postgres cannot store U+0000. Whichever route it arrives by, the log carries
    /// U+FFFD instead, and the live drive and a replay of that log hold the same text.
    #[test]
    fn a_nul_never_reaches_the_log_and_the_log_still_replays() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.admit(CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key: ContextEntryKey::new("client.catalog"),
            entry: ContextEntryInput {
                kind: ContextEntryKind::Catalog {
                    title: "cat\0alog".to_owned(),
                },
                preview: Some("cat\0alog".to_owned()),
                ..message_input(ContextMessageRole::User, BlobRef::from_bytes(b"body"))
            },
        });
        logged.admit(request_run_command(
            None,
            vec![ContextEntryInput {
                preview: Some("[image: a\0.png]".to_owned()),
                origin: Some("a\0".to_owned()),
                ..message_input(ContextMessageRole::User, BlobRef::from_bytes(b"input"))
            }],
            run_config(),
        ));
        let request = logged.until_generate();
        logged.resume(generation_result(
            &request,
            LlmGenerationStatus::Succeeded,
            LlmFinish::Stop,
            vec![ContextEntryInput {
                preview: Some("ELF\0\u{1}".to_owned()),
                ..message_input(
                    ContextMessageRole::Assistant,
                    BlobRef::from_bytes(b"answer"),
                )
            }],
            Vec::new(),
        ));
        logged.pump();

        // The events as committed, not encoded again, which would scrub them here.
        let stored = logged
            .log
            .iter()
            .map(|entry| serde_json::to_string(&entry.event).unwrap())
            .collect::<String>();
        assert!(!stored.contains("\\u0000"), "NUL reached the log: {stored}");
        assert!(stored.contains("cat\u{FFFD}alog"), "{stored}");
        assert!(stored.contains("[image: a\u{FFFD}.png]"), "{stored}");
        assert!(stored.contains("\"a\u{FFFD}\""), "{stored}");
        assert!(stored.contains("ELF\u{FFFD}"), "{stored}");
        logged.assert_replays(|_| {});
    }

    /// A proposed append is only a proposal: the state moves when committed entries
    /// come back. So when the store refuses one, the events can be dropped and the run
    /// failed from the state as it was, with the failure on the very next position.
    #[test]
    fn a_rejected_append_leaves_the_state_where_it_was_and_the_run_can_still_fail() {
        let mut logged = LoggedDrive::open(config(), &["tool_a"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        let before = logged.drive.state().clone();
        let head = before.reduced_to.clone();

        let proposed = logged
            .drive
            .resume_generation(
                tool_call_turn(
                    &request,
                    LlmFinish::ToolCalls,
                    vec![observed_call("call_a", "tool_a")],
                ),
                70,
            )
            .expect("a generation result the harness accepts");
        let CoreAgentAction::AppendEvents { expected_head, .. } = &proposed else {
            panic!("expected an append, got {proposed:?}");
        };
        assert_eq!(*expected_head, head);
        drop(proposed);
        assert_eq!(*logged.drive.state(), before, "nothing moved before commit");

        // The workflow rebuilds its drive from the state it holds.
        logged.drive =
            CoreAgentDrive::from_replayed(logged.drive.session_id().clone(), before.clone());
        let failed = logged
            .drive
            .admit_command(fail_run(request.run_id), 80)
            .expect("the run can still fail");
        let CoreAgentAction::AppendEvents { expected_head, .. } = &failed else {
            panic!("expected an append, got {failed:?}");
        };
        assert_eq!(
            *expected_head, head,
            "the failure takes the discarded position"
        );
        logged.commit(failed);
        assert_failed_run_leaves_a_working_session(&mut logged, |_| {});
    }

    #[test]
    fn failing_a_run_with_an_open_batch_answers_every_call_and_keeps_finished_ones() {
        let mut logged = LoggedDrive::open(config(), &["tool_a", "tool_b"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![
                observed_call("call_a", "tool_a"),
                observed_call("call_b", "tool_b"),
            ],
        ));
        let batch = logged.until_tools();
        let finished = per_call_result(
            &batch.calls[0].call_id,
            ToolCallStatus::Succeeded,
            Vec::new(),
        );
        let finished_content = finished.model_visible_context_entries[0].content.clone();
        let action = logged
            .drive
            .resume_tool_call(batch.batch_id, finished, 80)
            .expect("first result");
        logged.commit(action);

        let entries = logged.admit(fail_run(batch.run_id));
        assert_eq!(
            event_kinds(&entries),
            [
                crate::event_kind::CONTEXT_ENTRIES_APPLIED,
                crate::event_kind::RUN_FAILED
            ]
        );
        let results = logged
            .drive
            .state()
            .context
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, ContextEntryKind::ToolResult { .. }))
            .map(|entry| entry.content.clone())
            .collect::<Vec<_>>();
        assert_eq!(results[0], finished_content);
        assert_eq!(results[1].content_ref, crate::cancelled_tool_result_ref());
        assert_failed_run_leaves_a_working_session(&mut logged, |_| {});
    }

    #[test]
    fn failing_a_run_answers_a_tool_turn_whose_batch_never_started() {
        let mut logged = LoggedDrive::open(config(), &["tool_a"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_a", "tool_a")],
        ));
        assert!(
            logged
                .drive
                .state()
                .runs
                .active
                .as_ref()
                .unwrap()
                .tool_batches
                .is_empty()
        );

        logged.admit(fail_run(request.run_id));
        assert_eq!(
            context_kinds(&logged.drive),
            ["User", "call:call_a", "result:call_a"]
        );
        assert_failed_run_leaves_a_working_session(&mut logged, |_| {});
    }

    #[test]
    fn failing_a_run_parked_on_an_approval_ends_the_approval_in_the_log() {
        let (mut logged, batch) = runtime_approval_parked();
        let entries = logged.admit(fail_run(batch.run_id));
        assert_eq!(
            event_kinds(&entries),
            [
                crate::event_kind::CONTEXT_ENTRIES_APPLIED,
                crate::event_kind::INTERACTION_EXPIRED,
                crate::event_kind::RUN_FAILED
            ]
        );
        assert_failed_run_leaves_a_working_session(&mut logged, |_| {});
    }

    #[test]
    fn failing_a_run_writes_accepted_steering_down_after_answering_its_calls() {
        let (mut logged, batch) = runtime_approval_parked();
        logged.steer(batch.run_id, b"a correction");
        let entries = logged.admit(fail_run(batch.run_id));
        assert_eq!(
            event_kinds(&entries),
            [
                crate::event_kind::CONTEXT_ENTRIES_APPLIED,
                crate::event_kind::INTERACTION_EXPIRED,
                crate::event_kind::CONTEXT_ENTRIES_APPLIED,
                crate::event_kind::RUN_FAILED
            ]
        );
        let next = assert_failed_run_leaves_a_working_session(&mut logged, |_| {});
        assert!(
            openai_items(&next)
                .iter()
                .any(|entry| matches!(entry.source, ContextEntrySource::Steering { .. }))
        );
    }

    #[test]
    fn failing_a_run_in_flight_with_only_steering_open() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        let entries = logged.admit(fail_run(request.run_id));
        assert_eq!(
            event_kinds(&entries),
            [
                crate::event_kind::CONTEXT_ENTRIES_APPLIED,
                crate::event_kind::RUN_FAILED
            ]
        );
        assert_failed_run_leaves_a_working_session(&mut logged, |_| {});
    }

    #[test]
    fn failing_a_cancelling_run_keeps_its_steering_dropped_and_a_retry_is_a_no_op() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        logged.admit(CoreAgentCommand::CancelRun {
            run_id: request.run_id,
            requested_by: None,
        });
        logged.admit(fail_run(request.run_id));
        assert_eq!(steering_in_context(&logged.drive), 0);
        let retry = logged
            .drive
            .admit_command(fail_run(request.run_id), 60)
            .expect("retry");
        assert!(matches!(retry, CoreAgentAction::Idle));
    }

    #[test]
    fn failing_a_run_that_holds_a_parked_batch_cancels_its_promises_and_replays() {
        let mut logged = LoggedDrive::open(config(), &["await"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_wait", "await")],
        ));
        let batch = logged.until_tools();
        let run_id = batch.run_id;
        let parked = park_on_wait_promise(&mut logged.drive, &batch);
        let parked = logged
            .drive
            .resume_tool_batch_outcome(parked, 80)
            .expect("defer");
        logged.commit(parked);

        let entries = logged.admit(fail_run(run_id));
        assert_eq!(
            event_kinds(&entries),
            [
                crate::event_kind::CONTEXT_ENTRIES_APPLIED,
                crate::event_kind::RUN_FAILED,
                crate::event_kind::PROMISE_CANCELLED
            ]
        );
        assert_failed_run_leaves_a_working_session(&mut logged, |replayed| {
            insert_wait_promise(replayed, run_id)
        });
    }

    /// A claim events overtook passes once the host claims again. Anything else
    /// wrong with an unpark is wrong on every attempt, and the satisfied await keeps
    /// issuing it, so it has to reach the path that fails the run.
    #[test]
    fn an_unpark_refused_for_good_fails_the_run_and_an_overtaken_claim_is_only_rejected() {
        let mut logged = LoggedDrive::open(config(), &["await"]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_wait", "await")],
        ));
        let batch = logged.until_tools();
        let run_id = batch.run_id;
        let parked = park_on_wait_promise(&mut logged.drive, &batch);
        let parked = logged
            .drive
            .resume_tool_batch_outcome(parked, 80)
            .expect("defer");
        logged.commit(parked);

        let overtaken = unpark_tool_batch_command_with_claim(&batch, AwaitOutcome::Terminal);
        let rejection = rejection_of(
            logged
                .drive
                .admit_command(overtaken, 91)
                .expect_err("the wake is a timeout now"),
        );
        assert_eq!(rejection.kind, CommandRejectionKind::Conflict);

        let mut wrong_output = unpark_tool_batch_command(&batch);
        let CoreAgentCommand::UnparkToolBatch(command) = &mut wrong_output else {
            unreachable!("built as an unpark");
        };
        command.output = ToolBatchUnparkOutput::JoinedWorkflowCalls {
            additional_context: Vec::new(),
        };
        let refusal = logged
            .drive
            .admit_command(wrong_output, 91)
            .expect_err("wrong for this suspension on every attempt");
        assert_eq!(
            refusal.refusal_message(),
            Some("tool batch unpark output does not match the parked suspension")
        );

        logged.admit(fail_run(run_id));
        assert_failed_run_leaves_a_working_session(&mut logged, |replayed| {
            insert_wait_promise(replayed, run_id)
        });
    }

    /// The hold before a failure only writes steering down. A session over its
    /// compaction threshold must not get a provider call between the failed turn
    /// and the failed run: with the provider down, that call alone can outlast the
    /// retry budget before anyone hears about the failure.
    #[test]
    fn a_failing_run_writes_steering_down_without_compacting_first() {
        let mut logged = LoggedDrive::open(standalone_compaction_config(Some(10), Some(4)), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        let mut result = generation_result(
            &request,
            LlmGenerationStatus::Failed,
            LlmFinish::Failed,
            Vec::new(),
            Vec::new(),
        );
        result.facts.context_token_estimate = Some(TokenEstimate {
            tokens: 1_000,
            quality: crate::TokenEstimateQuality::ProviderCounted,
        });
        logged.resume(result);

        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert!(
            !logged.log.iter().any(|entry| matches!(
                entry.event,
                CoreAgentEvent::Context(ContextEvent::CompactionRequested { .. })
            )),
            "{:?}",
            event_kinds(&logged.log)
        );
        assert_eq!(steering_in_context(&logged.drive), 1);
        let failure = logged.last_run().failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::ModelFailure);
    }

    /// A generation ending for good needs no room either, however it ended.
    #[test]
    fn a_provider_cancel_writes_steering_down_without_compacting_first() {
        let mut logged = LoggedDrive::open(standalone_compaction_config(Some(10), Some(4)), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        let mut result = generation_result(
            &request,
            LlmGenerationStatus::Cancelled,
            LlmFinish::Cancelled,
            Vec::new(),
            Vec::new(),
        );
        result.facts.context_token_estimate = Some(TokenEstimate {
            tokens: 1_000,
            quality: crate::TokenEstimateQuality::ProviderCounted,
        });
        logged.resume(result);

        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert!(
            !logged.log.iter().any(|entry| matches!(
                entry.event,
                CoreAgentEvent::Context(ContextEvent::CompactionRequested { .. })
            )),
            "{:?}",
            event_kinds(&logged.log)
        );
        assert_eq!(steering_in_context(&logged.drive), 1);
    }

    fn provider_mcp_tool() -> ToolSpec {
        let mut tool = runtime_inject_mcp_tool("mcp_crm", crate::RemoteMcpApprovalPolicy::Never);
        if let ToolKind::RemoteMcp(remote) = &mut tool.kind {
            remote.execution = crate::RemoteMcpExecution::Provider;
        }
        tool
    }

    fn completions_config() -> SessionConfig {
        let mut config = config();
        config.model.api_kind = ProviderApiKind::OpenAiCompletions;
        config.model.provider_id = "deepseek".to_owned();
        config
    }

    /// What a host does with a refusal: nothing was appended, so it fails the run
    /// and carries on.
    fn fail_refused_run(logged: &mut LoggedDrive) -> RunId {
        let error = logged
            .drive
            .next_action_unbounded(60)
            .expect_err("the harness refuses this step");
        let message = error.refusal_message().expect("a refusal").to_owned();
        let message_ref = BlobRef::from_bytes(message.as_bytes());
        let run_id = logged
            .drive
            .state()
            .runs
            .active
            .as_ref()
            .expect("run")
            .run_id;
        logged.admit(CoreAgentCommand::FailRun {
            run_id,
            message_ref: message_ref.clone(),
        });
        assert_eq!(
            logged.last_run().failure.as_ref().unwrap().message_ref,
            Some(message_ref)
        );
        run_id
    }

    #[test]
    fn a_tool_choice_a_later_patch_removed_fails_the_run_and_keeps_the_session() {
        let mut logged = LoggedDrive::open(config(), &["tool_a"]);
        let run_config = RunConfig {
            tool_choice: Some(ToolChoice::Specific {
                tool_id: ToolId::new("tool_a"),
            }),
            ..RunConfig::default()
        };
        logged.admit(request_run_command(
            None,
            user_input(BlobRef::from_bytes(b"input")),
            run_config,
        ));
        logged.admit(CoreAgentCommand::PatchTools {
            expected_revision: None,
            patch: crate::ToolPatch {
                upsert: Vec::new(),
                remove: vec![ToolId::new("tool_a")],
            },
        });
        // The refusal comes when the turn plans, after the run has started.
        loop {
            match logged.drive.next_action_unbounded(60) {
                Ok(action @ CoreAgentAction::AppendEvents { .. }) => {
                    logged.commit(action);
                }
                Ok(other) => panic!("expected a refusal, got {other:?}"),
                Err(_) => break,
            }
        }
        fail_refused_run(&mut logged);
        logged.assert_replays(|_| {});
        logged.request_run(b"next");
        let next = logged.until_generate();
        assert_tool_calls_answered(openai_items(&next));
    }

    #[test]
    fn an_ineligible_tool_published_behind_a_run_fails_only_that_run() {
        let mut logged = LoggedDrive::open(completions_config(), &[]);
        logged.request_run(b"input");
        let tool = provider_mcp_tool();
        logged.admit(CoreAgentCommand::ReplaceTools {
            expected_revision: None,
            tools: BTreeMap::from([(tool.id.clone(), tool)]),
        });
        loop {
            match logged.drive.next_action_unbounded(60) {
                Ok(action @ CoreAgentAction::AppendEvents { .. }) => {
                    logged.commit(action);
                }
                Ok(other) => panic!("expected a refusal, got {other:?}"),
                Err(_) => break,
            }
        }
        fail_refused_run(&mut logged);
        logged.assert_replays(|_| {});

        // A later run on the same toolset is told at the door.
        let refused = logged
            .drive
            .admit_command(
                request_run_command(None, user_input(BlobRef::from_bytes(b"x")), run_config()),
                60,
            )
            .expect_err("refused at admission");
        assert_eq!(
            rejection_of(refused).kind,
            CommandRejectionKind::ProviderCompatibility
        );

        // Fixing the tool brings the session straight back, with all it was told.
        logged.admit(CoreAgentCommand::ReplaceTools {
            expected_revision: None,
            tools: BTreeMap::new(),
        });
        logged.request_run(b"next");
        logged.until_generate();
    }

    #[test]
    fn a_refused_compaction_with_no_run_finishes_failed_and_answers_its_waiter() {
        let mut logged = LoggedDrive::open(completions_config(), &[]);
        logged.admit(CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key: ContextEntryKey::new("note"),
            entry: message_input(ContextMessageRole::User, BlobRef::from_bytes(b"note")),
        });
        logged.admit(CoreAgentCommand::CompactContext);
        // Admission could not know: the tool arrived behind the request in this
        // fixture, the same way a catalog edit arrives behind a queued request.
        let tool = provider_mcp_tool();
        logged
            .drive
            .state
            .tooling
            .tools
            .insert(tool.id.clone(), tool);
        let error = logged
            .drive
            .next_action_unbounded(60)
            .expect_err("the compaction task is refused");
        assert!(error.refusal_message().is_some());
        let failure_ref = BlobRef::from_bytes(b"refused");
        let finished = logged
            .drive
            .resume_context_compaction(
                ContextCompactionResult {
                    usage: None,
                    calls: 0,
                    session_id: logged.drive.session_id().clone(),
                    context_revision: logged.drive.state().context.revision,
                    status: ContextCompactionStatus::Failed,
                    failure_ref: Some(failure_ref),
                    context_entries: Vec::new(),
                },
                70,
            )
            .expect("finish");
        commit_action(&mut logged.drive, finished);
        let compaction = &logged.drive.state().context.compaction;
        assert!(!compaction.is_pending());
        assert_eq!(
            compaction
                .last_manual_outcome
                .as_ref()
                .map(|outcome| outcome.revision),
            Some(logged.drive.state().context.revision)
        );
    }

    #[test]
    fn a_refusal_is_told_apart_from_everything_that_stays_fatal() {
        let domain = DomainError::InvariantViolation("the reason".to_owned());
        for error in [
            CoreAgentDriveError::Domain(domain.clone()),
            CoreAgentDriveError::Command(CommandError::Domain(domain.clone())),
            CoreAgentDriveError::Planning(PlanningError::Domain(domain)),
            CoreAgentDriveError::Planning(PlanningError::Rejected("the reason".to_owned())),
        ] {
            assert_eq!(error.refusal_message(), Some("the reason"));
        }
        assert_eq!(
            CoreAgentDriveError::Command(CommandError::Rejected(crate::CommandRejection::new(
                CommandRejectionKind::ActiveWork,
                "busy"
            )))
            .refusal_message(),
            None
        );
    }

    #[test]
    fn a_session_choice_left_dangling_fails_each_run_and_keeps_the_session() {
        let mut chosen = config();
        chosen.generation.tool_choice = Some(ToolChoice::Specific {
            tool_id: ToolId::new("mcp_crm"),
        });
        let mut logged = LoggedDrive::open(chosen.clone(), &["mcp_crm"]);
        logged.admit(CoreAgentCommand::PatchTools {
            expected_revision: None,
            patch: crate::ToolPatch {
                upsert: Vec::new(),
                remove: vec![ToolId::new("mcp_crm")],
            },
        });
        // A document carrying the choice still goes in: a profile cannot be refused
        // over a server that went away, and the runs are what report it.
        chosen.limits.max_turns = Some(9);
        logged.admit(CoreAgentCommand::ReplaceSessionConfig {
            expected_revision: None,
            config: chosen.clone(),
        });

        for input in [b"first".as_slice(), b"second".as_slice()] {
            // Nobody may be waiting on this run, so admission must not lose it.
            logged.admit(request_run_command(
                None,
                user_input(BlobRef::from_bytes(input)),
                run_config(),
            ));
            let refused = loop {
                match logged.drive.next_action_unbounded(60) {
                    Ok(action @ CoreAgentAction::AppendEvents { .. }) => {
                        logged.commit(action);
                    }
                    Ok(other) => panic!("expected a refusal, got {other:?}"),
                    Err(error) => break error,
                }
            };
            assert_eq!(
                refused.refusal_message(),
                Some("tool_choice references missing active tool mcp_crm")
            );
            fail_refused_run(&mut logged);
        }
        logged.assert_replays(|_| {});

        // Dropping the choice heals the session.
        chosen.generation.tool_choice = None;
        logged.admit(CoreAgentCommand::ReplaceSessionConfig {
            expected_revision: None,
            config: chosen,
        });
        logged.request_run(b"next");
        logged.until_generate();
    }

    /// A generation that calls one tool and counted this many tokens of context,
    /// through to the committed results of its batch.
    fn counted_tool_turn(logged: &mut LoggedDrive, tokens: u32) {
        let request = logged.until_generate();
        let call = observed_call(&format!("call-{}", request.turn_id), "search");
        let mut result = tool_call_turn(&request, LlmFinish::ToolCalls, vec![call]);
        result.facts.context_token_estimate = Some(TokenEstimate {
            tokens,
            quality: crate::TokenEstimateQuality::ProviderCounted,
        });
        logged.resume(result);
        let batch = logged.until_tools();
        let action = logged
            .drive
            .resume_tool_batch(completed_tool_result(&batch), 80)
            .expect("batch");
        logged.commit(action);
    }

    fn until_compaction(logged: &mut LoggedDrive) -> ContextCompactionRequest {
        match logged.pump() {
            CoreAgentAction::CompactContext { request } => request,
            other => panic!("expected a compaction, got {other:?}"),
        }
    }

    fn finish_compaction(
        logged: &mut LoggedDrive,
        request: &ContextCompactionRequest,
        status: ContextCompactionStatus,
    ) {
        let succeeded = status == ContextCompactionStatus::Succeeded;
        let action = logged
            .drive
            .resume_context_compaction(
                ContextCompactionResult {
                    usage: None,
                    calls: 1,
                    session_id: request.session_id.clone(),
                    context_revision: request.request.context.context_revision,
                    status,
                    failure_ref: (!succeeded).then(|| BlobRef::from_bytes(b"compaction failed")),
                    context_entries: if succeeded {
                        user_input(BlobRef::from_bytes(b"summary"))
                    } else {
                        Vec::new()
                    },
                },
                90,
            )
            .expect("compaction result");
        logged.commit(action);
    }

    fn watermark_session() -> LoggedDrive {
        let mut logged =
            LoggedDrive::open(standalone_compaction_config(Some(50), None), &["search"]);
        logged.request_run(b"input");
        logged
    }

    fn compaction_requests(logged: &LoggedDrive) -> usize {
        logged
            .log
            .iter()
            .filter(|entry| {
                matches!(
                    entry.event,
                    CoreAgentEvent::Context(ContextEvent::CompactionRequested { .. })
                )
            })
            .count()
    }

    #[test]
    fn a_failed_watermark_compaction_waits_for_growth_past_its_floor() {
        let mut logged = watermark_session();
        counted_tool_turn(&mut logged, 100);
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Failed);
        let floor = logged
            .drive
            .state()
            .context
            .compaction
            .failure_floor
            .clone()
            .expect("a failure leaves a floor");
        assert_eq!(floor.tokens, Some(100));
        assert_eq!(floor.entries, logged.drive.state().context.entries.len());

        // Over the threshold and short of the growth: no second paid failure.
        counted_tool_turn(&mut logged, 109);
        assert_eq!(compaction_requests(&logged), 1);
        counted_tool_turn(&mut logged, 110);
        let request = until_compaction(&mut logged);
        assert_eq!(compaction_requests(&logged), 2);

        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);
        assert_eq!(logged.drive.state().context.compaction.failure_floor, None);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn manual_compaction_and_overflow_recovery_ignore_the_failure_floor() {
        let mut logged = watermark_session();
        counted_tool_turn(&mut logged, 100);
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Failed);

        let request = logged.until_generate();
        let overflow = generation_result(
            &request,
            LlmGenerationStatus::Succeeded,
            LlmFinish::ContextLimit,
            Vec::new(),
            Vec::new(),
        );
        logged.resume(overflow);
        let request = until_compaction(&mut logged);
        assert_eq!(
            logged
                .drive
                .state()
                .context
                .compaction
                .pending_plan()
                .map(|plan| plan.trigger),
            Some(ContextCompactionTrigger::ContextLimit)
        );
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);

        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        // A failed overflow or manual attempt says nothing about the floor either.
        logged.drive.state.context.compaction.failure_floor = Some(crate::CompactionFailureFloor {
            tokens: Some(u32::MAX),
            entries: usize::MAX,
        });
        logged.admit(CoreAgentCommand::CompactContext);
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Failed);
        assert_eq!(
            logged
                .drive
                .state()
                .context
                .compaction
                .failure_floor
                .as_ref()
                .map(|floor| floor.entries),
            Some(usize::MAX)
        );
    }

    fn finished_run(logged: &mut LoggedDrive, text: &[u8]) {
        logged.request_run(text);
        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    }

    #[test]
    fn compaction_keeps_only_the_latest_session_identity_even_in_the_retained_tail() {
        let mut logged = LoggedDrive::open(standalone_compaction_config(None, None), &[]);
        let key = ContextEntryKey::new(crate::SESSION_IDENTITY_CONTEXT_KEY);
        let publish = |logged: &mut LoggedDrive, body: &[u8]| {
            logged.admit(CoreAgentCommand::UpsertContext {
                expected_revision: None,
                key: key.clone(),
                entry: catalog_input(BlobRef::from_bytes(body)),
            });
        };
        publish(&mut logged, b"initial");
        for text in [&b"one"[..], b"two", b"three"] {
            finished_run(&mut logged, text);
        }
        publish(&mut logged, b"renamed");
        finished_run(&mut logged, b"four");
        publish(&mut logged, b"visibility changed");
        let latest = crate::current_context_entry(logged.drive.state(), &key)
            .unwrap()
            .clone();
        logged.admit(CoreAgentCommand::CompactContext);
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);
        let identities = logged
            .drive
            .state()
            .context
            .entries
            .iter()
            .filter(|entry| entry.key.as_ref() == Some(&key))
            .collect::<Vec<_>>();
        assert_eq!(identities, [&latest]);
        logged.assert_replays(|_| {});
    }

    /// A superseded catalog version follows conversation retention: compaction
    /// removes one inside the prefix it covers and keeps one in the retained tail.
    #[test]
    fn compaction_keeps_a_superseded_catalog_version_in_the_retained_tail() {
        let mut logged = LoggedDrive::open(standalone_compaction_config(None, None), &[]);
        let catalog = |logged: &mut LoggedDrive, body: &[u8]| {
            logged.admit(CoreAgentCommand::UpsertContext {
                expected_revision: None,
                key: ContextEntryKey::new(TEST_CATALOG_KEY),
                entry: catalog_input(BlobRef::from_bytes(body)),
            });
        };
        let superseded = |logged: &LoggedDrive| {
            let state = logged.drive.state();
            state
                .context
                .entries
                .iter()
                .filter(|entry| matches!(entry.kind, ContextEntryKind::Catalog { .. }))
                .filter(|entry| {
                    crate::core::components::context::is_superseded_context_entry(
                        state,
                        entry.entry_id,
                    )
                })
                .map(|entry| entry.entry_id)
                .collect::<Vec<_>>()
        };

        catalog(&mut logged, b"v1");
        for text in [&b"one"[..], b"two", b"three"] {
            finished_run(&mut logged, text);
        }
        catalog(&mut logged, b"v2");
        finished_run(&mut logged, b"four");
        catalog(&mut logged, b"v3");
        let before = superseded(&logged);
        assert_eq!(before.len(), 2);

        logged.admit(CoreAgentCommand::CompactContext);
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);

        assert_eq!(superseded(&logged), vec![before[1]]);
    }

    /// Cancellation passes a compaction's hold, but only the run that owns the
    /// compaction takes it down: a session-level one carries on.
    #[test]
    fn cancelling_a_queued_run_leaves_a_session_level_compaction_running() {
        let mut logged = LoggedDrive::open(standalone_compaction_config(None, None), &[]);
        finished_run(&mut logged, b"one");
        finished_run(&mut logged, b"two");
        logged.request_run(b"queued");
        logged.admit(CoreAgentCommand::CompactContext);
        let compaction = &logged.drive.state().context.compaction;
        assert_eq!(compaction.pending_plan().expect("a plan").run_id, None);

        let run_id = logged.drive.state().runs.queued[0].run_id;
        logged.admit(CoreAgentCommand::CancelRun {
            requested_by: None,
            run_id,
        });
        assert!(logged.drive.state().runs.queued.is_empty());

        assert!(matches!(
            logged.pump(),
            CoreAgentAction::CompactContext { .. }
        ));
        assert!(logged.drive.state().context.compaction.is_pending());
        assert!(!logged.log.iter().any(|entry| matches!(
            entry.event,
            CoreAgentEvent::Context(ContextEvent::CompactionFinished { .. })
        )));
    }

    #[test]
    fn a_compaction_abandoned_with_its_run_leaves_no_floor() {
        let mut logged = watermark_session();
        counted_tool_turn(&mut logged, 100);
        until_compaction(&mut logged);
        logged.admit(CoreAgentCommand::CancelRun {
            requested_by: None,
            run_id: request_run_id(&logged),
        });
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        let compaction = &logged.drive.state().context.compaction;
        assert!(!compaction.is_pending());
        assert_eq!(compaction.failure_floor, None);
        logged.assert_replays(|_| {});
    }

    fn request_run_id(logged: &LoggedDrive) -> RunId {
        logged
            .drive
            .state()
            .runs
            .active
            .as_ref()
            .expect("an active run")
            .run_id
    }

    /// Tool results move the revision, so between turns the last generation's count
    /// is the only one a real adapter leaves.
    #[test]
    fn the_last_generations_count_triggers_compaction_between_turns() {
        let mut logged = watermark_session();
        counted_tool_turn(&mut logged, 100);
        let observed = loop {
            let action = logged.drive.next_action_unbounded(60).expect("next action");
            let observed = logged.drive.state().context.observed_tokens();
            logged.commit(action);
            if compaction_requests(&logged) > 0 {
                break observed;
            }
        };
        assert_eq!(observed, None, "the tool results moved the revision");
    }

    /// Anything sent during a compaction is held and lands right after it, which
    /// moves the revision past the observation. The count from before the compaction
    /// must not start a second one with no generation in between.
    #[test]
    fn steering_held_through_a_compaction_does_not_compact_again() {
        let mut logged = watermark_session();
        counted_tool_turn(&mut logged, 10);
        counted_tool_turn(&mut logged, 10);
        counted_tool_turn(&mut logged, 100);
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);
        logged.steer(request_run_id(&logged), b"held through the compaction");

        let request = logged.until_generate();
        assert_eq!(compaction_requests(&logged), 1);
        assert_eq!(steering_in_context(&logged.drive), 1);

        // The next count is fresh and fires as usual.
        assert_eq!(logged.until_generate().turn_id, request.turn_id);
        counted_tool_turn(&mut logged, 100);
        until_compaction(&mut logged);
        assert_eq!(compaction_requests(&logged), 2);
        logged.assert_replays(|_| {});
    }

    /// A failed attempt's count is out of date in the same way: the retry has to wait
    /// for a generation to say how big the context is now.
    #[test]
    fn a_failed_compaction_is_followed_by_a_generation() {
        let mut logged = watermark_session();
        counted_tool_turn(&mut logged, 100);
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Failed);
        logged.drive.state.context.compaction.failure_floor = None;
        logged.steer(request_run_id(&logged), b"moves the revision");
        logged.until_generate();
        assert_eq!(compaction_requests(&logged), 1);
    }

    /// A run ending over the watermark reaches its terminal and goes idle, so whoever
    /// waits on that terminal does not wait behind a summary. The next run pays,
    /// before its input is in context, on the count the last generation left.
    #[test]
    fn a_run_ending_over_the_watermark_compacts_when_the_next_run_starts() {
        let mut logged = watermark_session();
        let request = logged.until_generate();
        let mut result = final_turn(&request);
        result.facts.context_token_estimate = Some(TokenEstimate {
            tokens: 100,
            quality: crate::TokenEstimateQuality::ProviderCounted,
        });
        logged.resume(result);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_eq!(logged.last_run().status, RunStatus::Completed);
        assert_eq!(compaction_requests(&logged), 0);
        assert_eq!(logged.drive.state().context.observed_tokens(), Some(100));

        logged.request_run(b"second");
        let request = until_compaction(&mut logged);
        let run = logged.drive.state().runs.active.as_ref().expect("a run");
        assert!(run.input_entry_ids.is_empty(), "the input arrives after");
        assert_eq!(
            logged
                .drive
                .state()
                .context
                .compaction
                .pending_plan()
                .and_then(|plan| plan.run_id),
            Some(run.run_id)
        );
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);
        let request = logged.until_generate();
        assert!(
            request
                .request
                .context
                .entries
                .iter()
                .any(|entry| entry.content.content_ref == BlobRef::from_bytes(b"second"))
        );
        logged.assert_replays(|_| {});
    }

    /// Context that moved between runs has no count, so the first turn simply runs.
    /// The next count or the provider's overflow is the backstop.
    #[test]
    fn context_moved_between_runs_leaves_the_next_run_to_its_first_turn() {
        let mut logged = watermark_session();
        let request = logged.until_generate();
        let mut result = final_turn(&request);
        result.facts.context_token_estimate = Some(TokenEstimate {
            tokens: 100,
            quality: crate::TokenEstimateQuality::ProviderCounted,
        });
        logged.resume(result);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        logged.admit(CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key: ContextEntryKey::new("note"),
            entry: message_input(ContextMessageRole::User, BlobRef::from_bytes(b"note")),
        });

        logged.request_run(b"second");
        logged.until_generate();
        assert_eq!(compaction_requests(&logged), 0);
    }

    #[test]
    fn a_manual_compaction_still_runs_with_no_run() {
        let mut logged = watermark_session();
        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        logged.admit(CoreAgentCommand::CompactContext);
        until_compaction(&mut logged);
    }

    /// One append of unkeyed or keyed entries, however many there are.
    fn append_entries(
        logged: &mut LoggedDrive,
        inputs: Vec<(
            Option<ContextEntryKey>,
            ContextEntrySource,
            ContextEntryInput,
        )>,
    ) {
        let entries = crate::core::components::context::context_entries_from_inputs(
            logged.drive.state(),
            inputs,
        )
        .expect("entries");
        let action = logged
            .drive
            .append_action(
                vec![CoreAgentEventProposal::new(
                    CoreAgentJoins::default(),
                    CoreAgentEvent::Context(ContextEvent::entries_applied(
                        logged.drive.state().context.revision,
                        entries,
                    )),
                )],
                55,
            )
            .expect("append");
        logged.commit(action);
    }

    /// Bring active context up to this many entries of plain conversation, which
    /// compaction may rewrite.
    fn fill_context_to(logged: &mut LoggedDrive, count: usize) {
        let missing = count - logged.drive.state().context.entries.len();
        let inputs = (0..missing)
            .map(|index| {
                (
                    None,
                    ContextEntrySource::ContextEdit,
                    message_input(
                        ContextMessageRole::User,
                        BlobRef::from_bytes(format!("note {index}").as_bytes()),
                    ),
                )
            })
            .collect();
        append_entries(logged, inputs);
    }

    /// Entries compaction must keep.
    fn fill_with_instructions(logged: &mut LoggedDrive, count: usize) {
        let inputs = (0..count)
            .map(|index| {
                (
                    Some(ContextEntryKey::new(format!("instructions.{index}"))),
                    ContextEntrySource::ContextEdit,
                    instruction_input(BlobRef::from_bytes(b"always")),
                )
            })
            .collect();
        append_entries(logged, inputs);
    }

    fn finish_run_with_answer(logged: &mut LoggedDrive) {
        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    }

    #[test]
    fn the_entry_count_compacts_on_every_enabled_policy_with_no_token_count() {
        for policy in [
            CompactionPolicy::ProviderStandalone {
                compact_threshold_tokens: None,
                target_tokens: None,
            },
            CompactionPolicy::ProviderTriggered {
                compact_threshold_tokens: None,
            },
        ] {
            let mut config = config();
            config.context.compaction = Some(policy);
            let mut logged = LoggedDrive::open(config, &[]);
            fill_context_to(&mut logged, crate::ENTRY_COUNT_COMPACTION_TRIGGER);
            assert!(
                matches!(logged.pump(), CoreAgentAction::Idle),
                "no run, no compaction"
            );

            logged.request_run(b"input");
            let request = until_compaction(&mut logged);
            assert_eq!(
                logged
                    .drive
                    .state()
                    .context
                    .compaction
                    .pending_plan()
                    .map(|plan| plan.trigger),
                Some(ContextCompactionTrigger::HighWatermark)
            );
            finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);
            assert!(logged.drive.state().context.entries.len() < 10);
            logged.until_generate();
            logged.assert_replays(|_| {});
        }
    }

    #[test]
    fn below_the_entry_trigger_or_with_compaction_disabled_nothing_compacts() {
        let mut below = LoggedDrive::open(compaction_config(), &[]);
        // Its input is the last entry short of the trigger.
        fill_context_to(&mut below, crate::ENTRY_COUNT_COMPACTION_TRIGGER - 2);
        below.request_run(b"input");
        below.until_generate();
        assert_eq!(compaction_requests(&below), 0);

        let mut config = config();
        config.context.compaction = Some(CompactionPolicy::Disabled);
        let mut disabled = LoggedDrive::open(config, &[]);
        fill_context_to(&mut disabled, crate::ENTRY_COUNT_COMPACTION_TRIGGER);
        disabled.request_run(b"input");
        disabled.until_generate();
        assert_eq!(compaction_requests(&disabled), 0);
    }

    #[test]
    fn the_entry_trigger_waits_for_growth_past_a_failure() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        fill_context_to(&mut logged, crate::ENTRY_COUNT_COMPACTION_TRIGGER);
        logged.request_run(b"input");
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Failed);
        finish_run_with_answer(&mut logged);
        assert_eq!(compaction_requests(&logged), 1);

        // Its input is the last entry short of the growth, and its answer reaches it.
        fill_context_to(&mut logged, 1_648);
        logged.request_run(b"short of the growth");
        finish_run_with_answer(&mut logged);
        assert_eq!(compaction_requests(&logged), 1);
        assert_eq!(logged.drive.state().context.entries.len(), 1_650);

        logged.request_run(b"past it");
        until_compaction(&mut logged);
        assert_eq!(compaction_requests(&logged), 2);
        logged.assert_replays(|_| {});
    }

    /// With no prefix there is nothing to summarize, and with a tail this large a
    /// summary would not help: both would otherwise repeat at every boundary.
    #[test]
    fn the_entry_trigger_needs_a_prefix_that_gets_it_back_under() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        fill_with_instructions(&mut logged, crate::ENTRY_COUNT_COMPACTION_TRIGGER);

        logged.request_run(b"no prefix");
        finish_run_with_answer(&mut logged);
        assert_eq!(compaction_requests(&logged), 0);

        // Now there is conversation to summarize, and the result would stay at the trigger.
        logged.request_run(b"a prefix of no use");
        finish_run_with_answer(&mut logged);
        assert_eq!(compaction_requests(&logged), 0);
    }

    fn assert_stopped_by_the_entry_guard(logged: &LoggedDrive) {
        let run = logged.last_run();
        assert_eq!(run.status, RunStatus::Failed);
        let failure = run.failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::ContextFailure);
        assert_eq!(failure.message_ref, Some(crate::entry_guard_failure_ref()));
    }

    /// The whole journey of a compaction that keeps failing: the floor climbs towards
    /// the guard, the guard ignores it, each run gets one attempt and then fails, and
    /// the first attempt to succeed puts the session back to work with nobody's help.
    #[test]
    fn the_entry_guard_gives_each_run_one_attempt_and_heals_when_compaction_works() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        for entries in [1_500, 1_650, 1_815, 1_996] {
            fill_context_to(&mut logged, entries);
            logged.request_run(b"input");
            let request = until_compaction(&mut logged);
            finish_compaction(&mut logged, &request, ContextCompactionStatus::Failed);
            finish_run_with_answer(&mut logged);
        }
        let floor = logged
            .drive
            .state()
            .context
            .compaction
            .failure_floor
            .clone();
        assert_eq!(floor.expect("floor").entries, 1_996);
        assert_eq!(compaction_requests(&logged), 4);

        fill_context_to(&mut logged, crate::ENTRY_GUARD_LIMIT);
        for attempts in [5, 6] {
            logged.request_run(b"stopped");
            let request = until_compaction(&mut logged);
            assert_eq!(compaction_requests(&logged), attempts);
            finish_compaction(&mut logged, &request, ContextCompactionStatus::Failed);
            assert!(matches!(logged.pump(), CoreAgentAction::Idle));
            assert_stopped_by_the_entry_guard(&logged);
            assert_eq!(compaction_requests(&logged), attempts);
            assert_eq!(
                logged.drive.state().context.entries.len(),
                crate::ENTRY_GUARD_LIMIT,
                "a stopped run's input stays out of context"
            );
        }

        logged.request_run(b"healed");
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);
        finish_run_with_answer(&mut logged);
        assert_eq!(logged.last_run().status, RunStatus::Completed);
        assert_eq!(logged.drive.state().context.compaction.failure_floor, None);
        logged.assert_replays(|_| {});
    }

    /// A run crossing the limit stops at its next boundary, not only at its start, and
    /// steering it had accepted reaches the next run as history.
    #[test]
    fn a_run_crossing_the_entry_guard_writes_steering_down_before_failing() {
        let mut logged = LoggedDrive::open(compaction_config(), &["search"]);
        fill_context_to(&mut logged, crate::ENTRY_GUARD_LIMIT - 2);
        logged.request_run(b"input");
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Failed);

        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        let call = observed_call("call-1", "search");
        logged.resume(tool_call_turn(&request, LlmFinish::ToolCalls, vec![call]));
        let batch = logged.until_tools();
        let action = logged
            .drive
            .resume_tool_batch(completed_tool_result(&batch), 80)
            .expect("batch");
        logged.commit(action);

        let request = until_compaction(&mut logged);
        assert_eq!(compaction_requests(&logged), 2, "past a floor of 1,998");
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Failed);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_stopped_by_the_entry_guard(&logged);
        assert_eq!(steering_in_context(&logged.drive), 1);
        logged.assert_replays(|_| {});
    }

    /// Disabled reaches the guard with no attempt to make. Manual compaction is still
    /// allowed, and it is the way out the failure names.
    #[test]
    fn a_disabled_session_fails_at_the_entry_guard_until_someone_compacts() {
        let mut config = config();
        config.context.compaction = Some(CompactionPolicy::Disabled);
        let mut logged = LoggedDrive::open(config, &[]);
        fill_context_to(&mut logged, crate::ENTRY_GUARD_LIMIT);

        logged.request_run(b"stopped");
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_stopped_by_the_entry_guard(&logged);
        assert_eq!(compaction_requests(&logged), 0);

        logged.admit(CoreAgentCommand::CompactContext);
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);
        logged.request_run(b"running again");
        finish_run_with_answer(&mut logged);
        assert_eq!(logged.last_run().status, RunStatus::Completed);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn with_nothing_to_compact_the_entry_guard_fails_the_run() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        fill_with_instructions(&mut logged, crate::ENTRY_GUARD_LIMIT);
        logged.request_run(b"stopped");
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_stopped_by_the_entry_guard(&logged);
        assert_eq!(compaction_requests(&logged), 0);
    }

    /// A compaction that succeeds and stays over the limit has had its one attempt.
    #[test]
    fn a_success_that_stays_over_the_entry_guard_still_fails_the_run() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        fill_with_instructions(&mut logged, crate::ENTRY_GUARD_LIMIT - 1);
        fill_context_to(&mut logged, crate::ENTRY_GUARD_LIMIT);
        logged.request_run(b"stopped");
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_stopped_by_the_entry_guard(&logged);
        assert_eq!(compaction_requests(&logged), 1);
    }

    /// Context appended after the last turn sits in the retained tail. A run stopped at
    /// the guard starts no turn that would roll it out, so the attempt has to cover it
    /// or every later run fails the same way.
    #[test]
    fn compaction_at_the_entry_guard_covers_the_retained_tail() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        for _ in 0..3 {
            logged.request_run(b"earlier");
            finish_run_with_answer(&mut logged);
        }
        fill_context_to(&mut logged, crate::ENTRY_GUARD_LIMIT);

        logged.request_run(b"input");
        let request = until_compaction(&mut logged);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);
        finish_run_with_answer(&mut logged);

        assert_eq!(logged.last_run().status, RunStatus::Completed);
        assert_eq!(compaction_requests(&logged), 1);
        assert!(logged.drive.state().context.entries.len() < 10);
        logged.assert_replays(|_| {});
    }

    /// A long run that gets back under the limit may meet the guard again much later,
    /// and that time is a new attempt.
    #[test]
    fn getting_back_under_the_entry_guard_earns_another_attempt() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        fill_context_to(&mut logged, crate::ENTRY_GUARD_LIMIT);
        logged.request_run(b"input");
        let request = until_compaction(&mut logged);
        let run = logged.drive.state().runs.active.as_ref().expect("a run");
        assert!(run.entry_guard_attempted);
        finish_compaction(&mut logged, &request, ContextCompactionStatus::Succeeded);
        let run = logged.drive.state().runs.active.as_ref().expect("a run");
        assert!(!run.entry_guard_attempted);
        logged.assert_replays(|_| {});
    }

    /// An attempt below the limit is the ordinary trigger, and spends nothing.
    #[test]
    fn an_attempt_below_the_entry_guard_does_not_spend_the_runs_attempt() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        fill_context_to(&mut logged, crate::ENTRY_COUNT_COMPACTION_TRIGGER);
        logged.request_run(b"input");
        until_compaction(&mut logged);
        let run = logged.drive.state().runs.active.as_ref().expect("a run");
        assert!(!run.entry_guard_attempted);
    }

    fn rejected_turn(request: &LlmGenerationRequest) -> LlmGenerationResult {
        generation_result(
            request,
            LlmGenerationStatus::Rejected,
            LlmFinish::Failed,
            Vec::new(),
            Vec::new(),
        )
    }

    /// Each withdrawal of rejected input in the log: its position, its joins and
    /// the entries it removed.
    fn rejected_input_withdrawals(
        log: &[CoreAgentEntry],
    ) -> Vec<(usize, &CoreAgentJoins, &[ContextEntryId])> {
        log.iter()
            .enumerate()
            .filter_map(|(index, entry)| match &entry.event {
                CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                    entry_ids,
                    reason: ContextRemovalReason::InputRejected,
                    ..
                }) => Some((index, &entry.joins, entry_ids.as_slice())),
                _ => None,
            })
            .collect()
    }

    fn input_entries_of(entries: &[ContextEntry], run_id: RunId) -> Vec<ContextEntryId> {
        entries
            .iter()
            .filter(|entry| {
                matches!(entry.source, ContextEntrySource::RunInput { run_id: of, .. } if of == run_id)
            })
            .map(|entry| entry.entry_id)
            .collect()
    }

    fn assert_failed_as_rejected(logged: &LoggedDrive) {
        let run = logged.last_run();
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(
            run.failure.as_ref().map(|failure| &failure.kind),
            Some(&RunFailureKind::RequestRejected)
        );
    }

    /// The session this is for: a message the provider will never take must not be
    /// sent again by every run after it.
    #[test]
    fn a_rejected_first_request_withdraws_the_runs_input_before_the_run_fails() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"earlier");
        let request = logged.until_generate();
        logged.resume(final_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        let earlier = logged.drive.state().context.entries.clone();

        logged.request_run(b"an image this model cannot read");
        let request = logged.until_generate();
        let input = input_entries_of(openai_items(&request), request.run_id);
        assert_eq!(input.len(), 1);
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.input_consumed_by_turn_id, Some(request.turn_id));
        assert!(!run.input_delivered, "planned is not delivered");
        logged.resume(rejected_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        // Rejected turn, withdrawal, failure: in that order and nothing between.
        let tail = &logged.log[logged.log.len() - 3..];
        assert!(matches!(
            tail[0].event,
            CoreAgentEvent::Turn(TurnEvent::Completed {
                outcome: TurnOutcome::Rejected { .. },
                ..
            })
        ));
        let withdrawals = rejected_input_withdrawals(&logged.log);
        let [(index, joins, entry_ids)] = withdrawals.as_slice() else {
            panic!("one withdrawal, got {withdrawals:?}");
        };
        assert_eq!(*index, logged.log.len() - 2);
        assert_eq!(*entry_ids, input.as_slice());
        assert_eq!(joins.run_id, Some(request.run_id));
        assert_eq!(joins.turn_id, Some(request.turn_id));
        assert!(matches!(
            tail[2].event,
            CoreAgentEvent::Run(RunEvent::Failed { .. })
        ));
        assert_failed_as_rejected(&logged);
        assert_eq!(turns_started(&logged.log), 2, "no turn after the rejection");

        // Only the active context changed. The record still has what was sent.
        assert_eq!(logged.drive.state().context.entries, earlier);
        let recorded = logged.last_run().source.input();
        assert_eq!(
            recorded[0].content.content_ref,
            BlobRef::from_bytes(b"an image this model cannot read")
        );
        logged.assert_replays(|_| {});

        // The session goes on as if the message had never been sent.
        logged.request_run(b"next");
        let next = logged.until_generate();
        assert!(
            openai_items(&next)
                .iter()
                .all(|entry| !input.contains(&entry.entry_id))
        );
        assert_eq!(
            input_entries_of(openai_items(&next), request.run_id),
            Vec::<ContextEntryId>::new()
        );
        logged.resume(final_turn(&next));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_eq!(logged.last_run().status, RunStatus::Completed);
        assert_eq!(rejected_input_withdrawals(&logged.log).len(), 1);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn every_entry_of_a_rejected_input_is_withdrawn_together() {
        let mut logged = LoggedDrive::open(config(), &[]);
        let image = ContextEntryInput {
            preview: Some("[image: chart.png]".to_owned()),
            content: crate::ContentRef {
                content_ref: BlobRef::from_bytes(b"png-bytes"),
                media_type: Some("image/png".to_owned()),
                provider_kind: None,
            },
            ..message_input(ContextMessageRole::User, BlobRef::from_bytes(b"png-bytes"))
        };
        logged.admit(request_run_command(
            None,
            vec![
                message_input(
                    ContextMessageRole::User,
                    BlobRef::from_bytes(b"look at this"),
                ),
                image,
            ],
            run_config(),
        ));
        let request = logged.until_generate();
        let input = input_entries_of(openai_items(&request), request.run_id);
        assert_eq!(input.len(), 2);
        logged.resume(rejected_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        let withdrawals = rejected_input_withdrawals(&logged.log);
        let [(_, _, entry_ids)] = withdrawals.as_slice() else {
            panic!("one withdrawal, got {withdrawals:?}");
        };
        assert_eq!(*entry_ids, input.as_slice());
        assert!(logged.drive.state().context.entries.is_empty());
        assert_failed_as_rejected(&logged);
        logged.assert_replays(|_| {});
    }

    /// The model answered the input with a tool call, and that call and its result
    /// are in the context. Taking the input out from under them would leave a
    /// conversation nobody had. The answering turn's record is pruned by then, so
    /// this reads the run's own marker.
    #[test]
    fn a_rejection_after_the_model_answered_the_input_withdraws_nothing() {
        let mut logged = LoggedDrive::open(config(), &["tool_a"]);
        logged.request_run(b"input");
        tool_round(&mut logged, 0);
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert!(run.input_delivered);
        let request = logged.until_generate();
        let before = logged.drive.state().context.entries.clone();
        logged.resume(rejected_turn(&request));
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.turns.len(), 1, "only the rejected turn is still held");
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        assert!(rejected_input_withdrawals(&logged.log).is_empty());
        assert_eq!(logged.drive.state().context.entries, before);
        assert_eq!(
            input_entries_of(&logged.drive.state().context.entries, request.run_id).len(),
            1
        );
        assert_failed_as_rejected(&logged);
        logged.assert_replays(|_| {});
    }

    /// An overflow keeps nothing of the model's, so the retry after compaction is
    /// still the first time the input could be delivered.
    #[test]
    fn a_rejection_after_an_overflow_and_compaction_still_withdraws_the_input() {
        let mut logged = LoggedDrive::open(compaction_config(), &[]);
        // Enough settled turns that compaction covers a prefix and leaves the tail.
        for text in [&b"first"[..], b"second", b"third"] {
            logged.request_run(text);
            let request = logged.until_generate();
            logged.resume(final_turn(&request));
            assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        }

        logged.request_run(b"input");
        let request = logged.until_generate();
        let input = input_entries_of(openai_items(&request), request.run_id);
        logged.resume(overflow_result(&request));
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert!(!run.input_delivered, "an overflow delivers nothing");
        let compaction = until_compaction(&mut logged);
        finish_compaction(&mut logged, &compaction, ContextCompactionStatus::Succeeded);
        let retry = logged.until_generate();
        assert_eq!(
            input_entries_of(openai_items(&retry), retry.run_id),
            input,
            "the retry carries the input again"
        );
        logged.resume(rejected_turn(&retry));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        let withdrawals = rejected_input_withdrawals(&logged.log);
        let [(_, joins, entry_ids)] = withdrawals.as_slice() else {
            panic!("one withdrawal, got {withdrawals:?}");
        };
        assert_eq!(*entry_ids, input.as_slice());
        assert_eq!(joins.turn_id, Some(retry.turn_id));
        assert_failed_as_rejected(&logged);
        logged.assert_replays(|_| {});
    }

    /// One tool round with a steer landing while the batch runs, so the next
    /// request is the first to carry it.
    fn tool_round_with_steering(logged: &mut LoggedDrive, text: &[u8]) {
        let request = logged.until_generate();
        logged.resume(tool_call_turn(
            &request,
            LlmFinish::ToolCalls,
            vec![observed_call("call_steered", "tool_a")],
        ));
        let batch = logged.until_tools();
        logged.steer(batch.run_id, text);
        let action = logged
            .drive
            .resume_tool_batch(completed_tool_result(&batch), 80)
            .expect("resume batch");
        logged.commit(action);
    }

    fn steering_entries_of(entries: &[ContextEntry]) -> Vec<ContextEntryId> {
        entries
            .iter()
            .filter(|entry| matches!(entry.source, ContextEntrySource::Steering { .. }))
            .map(|entry| entry.entry_id)
            .collect()
    }

    /// The input was answered; the steer went out for the first time with the
    /// request the provider refused.
    #[test]
    fn steering_first_carried_by_a_rejected_request_is_withdrawn_and_the_input_stays() {
        let mut logged = LoggedDrive::open(config(), &["tool_a"]);
        logged.request_run(b"input");
        tool_round_with_steering(&mut logged, b"a correction it cannot read");
        let request = logged.until_generate();
        let steering = steering_entries_of(openai_items(&request));
        assert_eq!(steering.len(), 1);
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert_eq!(run.steering[0].consumed_by_turn_id, Some(request.turn_id));
        assert!(!run.steering[0].delivered);
        logged.resume(rejected_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        let withdrawals = rejected_input_withdrawals(&logged.log);
        let [(_, joins, entry_ids)] = withdrawals.as_slice() else {
            panic!("one withdrawal, got {withdrawals:?}");
        };
        assert_eq!(*entry_ids, steering.as_slice());
        assert_eq!(joins.turn_id, Some(request.turn_id));
        let entries = &logged.drive.state().context.entries;
        assert_eq!(input_entries_of(entries, request.run_id).len(), 1);
        assert_eq!(steering_in_context(&logged.drive), 0);
        assert_tool_calls_answered(entries);
        assert_failed_as_rejected(&logged);
        logged.assert_replays(|_| {});
    }

    #[test]
    fn steering_the_model_answered_in_an_earlier_turn_survives_a_later_rejection() {
        let mut logged = LoggedDrive::open(config(), &["tool_a"]);
        logged.request_run(b"input");
        tool_round_with_steering(&mut logged, b"a correction");
        tool_round(&mut logged, 1);
        let run = logged.drive.state().runs.active.as_ref().expect("active");
        assert!(run.steering[0].delivered);
        let request = logged.until_generate();
        logged.resume(rejected_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        assert!(rejected_input_withdrawals(&logged.log).is_empty());
        assert_eq!(steering_in_context(&logged.drive), 1);
        assert_failed_as_rejected(&logged);
        logged.assert_replays(|_| {});
    }

    /// The API acknowledged this steer and no request carried it, so nothing
    /// rejected it. It is written down for the next run while the input goes.
    #[test]
    fn steering_no_request_carried_is_still_written_when_the_input_is_withdrawn() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.steer(request.run_id, b"a correction");
        logged.resume(rejected_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        let tail = &logged.log[logged.log.len() - 3..];
        assert!(matches!(
            tail[0].event,
            CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                reason: ContextRemovalReason::InputRejected,
                ..
            })
        ));
        let CoreAgentEvent::Context(ContextEvent::EntriesApplied { entries, .. }) = &tail[1].event
        else {
            panic!("the steer is written after the withdrawal: {:?}", tail[1]);
        };
        assert!(matches!(
            entries[0].source,
            ContextEntrySource::Steering { .. }
        ));
        assert!(matches!(
            tail[2].event,
            CoreAgentEvent::Run(RunEvent::Failed { .. })
        ));
        let entries = &logged.drive.state().context.entries;
        assert!(input_entries_of(entries, request.run_id).is_empty());
        assert_eq!(steering_in_context(&logged.drive), 1);
        assert_failed_as_rejected(&logged);
        logged.assert_replays(|_| {});

        logged.request_run(b"next");
        let next = logged.until_generate();
        assert_eq!(steering_entries_of(openai_items(&next)).len(), 1);
        assert!(input_entries_of(openai_items(&next), request.run_id).is_empty());
    }

    /// Only a rejection says the provider would not take the request. An outage,
    /// a filtered or truncated answer and a provider's own cancel leave the input
    /// where it is, to be retried.
    #[test]
    fn a_turn_that_fails_any_other_way_keeps_the_runs_input() {
        for (status, finish) in [
            (LlmGenerationStatus::Failed, LlmFinish::Failed),
            (LlmGenerationStatus::Failed, LlmFinish::Length),
            (LlmGenerationStatus::Succeeded, LlmFinish::Length),
            (LlmGenerationStatus::Failed, LlmFinish::ContentFilter),
            (LlmGenerationStatus::Succeeded, LlmFinish::ContentFilter),
            (LlmGenerationStatus::Cancelled, LlmFinish::Cancelled),
        ] {
            let mut logged = LoggedDrive::open(config(), &[]);
            logged.request_run(b"input");
            let request = logged.until_generate();
            logged.resume(generation_result(
                &request,
                status.clone(),
                finish.clone(),
                Vec::new(),
                Vec::new(),
            ));
            assert!(matches!(logged.pump(), CoreAgentAction::Idle));

            assert_eq!(logged.last_run().status, RunStatus::Failed);
            assert!(
                rejected_input_withdrawals(&logged.log).is_empty(),
                "{status:?} {finish:?}"
            );
            assert_eq!(
                input_entries_of(&logged.drive.state().context.entries, request.run_id).len(),
                1,
                "{status:?} {finish:?}"
            );
        }
    }

    /// A cancel that lands after the rejection ends the run as cancelled. What the
    /// provider refused goes all the same, or the next run would send it again.
    #[test]
    fn a_cancel_arriving_after_a_rejection_still_withdraws_the_input() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(rejected_turn(&request));
        logged.admit(CoreAgentCommand::CancelRun {
            run_id: request.run_id,
            requested_by: None,
        });
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        let tail = &logged.log[logged.log.len() - 2..];
        assert!(matches!(
            tail[0].event,
            CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                reason: ContextRemovalReason::InputRejected,
                ..
            })
        ));
        assert!(matches!(
            tail[1].event,
            CoreAgentEvent::Run(RunEvent::Cancelled { .. })
        ));
        assert_eq!(logged.last_run().status, RunStatus::Cancelled);
        assert!(logged.drive.state().context.entries.is_empty());
        logged.assert_replays(|_| {});
    }

    /// State written before delivery was recorded says nothing either way. It reads
    /// as delivered, so a run that crosses the change is never stripped of input a
    /// model may have answered.
    #[test]
    fn state_recorded_before_delivery_was_tracked_withdraws_nothing() {
        let mut logged = LoggedDrive::open(config(), &["tool_a"]);
        logged.request_run(b"input");
        tool_round_with_steering(&mut logged, b"a correction");
        let request = logged.until_generate();

        let mut stored = serde_json::to_value(logged.drive.state()).expect("state encodes");
        let run = &mut stored["runs"]["active"];
        assert_eq!(run["input_delivered"], serde_json::json!(true));
        assert_eq!(run["steering"][0]["delivered"], serde_json::json!(false));
        run.as_object_mut()
            .expect("run")
            .remove("input_delivered")
            .expect("field");
        run["steering"][0]
            .as_object_mut()
            .expect("batch")
            .remove("delivered")
            .expect("field");
        let restored: CoreAgentState = serde_json::from_value(stored).expect("old state decodes");
        let run = restored.runs.active.as_ref().expect("active");
        assert!(run.input_delivered);
        assert!(run.steering[0].delivered);

        let mut drive = CoreAgentDrive::from_replayed(logged.drive.session_id().clone(), restored);
        let action = drive
            .resume_generation(rejected_turn(&request), 70)
            .expect("resume");
        let mut log = commit_action(&mut drive, action);
        loop {
            match drive.next_action_unbounded(71).expect("next action") {
                action @ CoreAgentAction::AppendEvents { .. } => {
                    log.extend(commit_action(&mut drive, action));
                }
                CoreAgentAction::Idle => break,
                other => panic!("unexpected action {other:?}"),
            }
        }

        assert!(rejected_input_withdrawals(&log).is_empty());
        let entries = &drive.state().context.entries;
        assert_eq!(input_entries_of(entries, request.run_id).len(), 1);
        assert_eq!(steering_entries_of(entries).len(), 1);
        let run = drive.state().runs.finished.last().expect("finished");
        assert_eq!(
            run.failure.as_ref().map(|failure| &failure.kind),
            Some(&RunFailureKind::RequestRejected)
        );
    }

    /// A rejected turn whose runtime named the entries the rejection is about.
    fn rejected_turn_about(
        request: &LlmGenerationRequest,
        entry_ids: Vec<ContextEntryId>,
    ) -> LlmGenerationResult {
        LlmGenerationResult {
            rejected_entry_ids: entry_ids,
            ..rejected_turn(request)
        }
    }

    /// The runtime knows which entries a rejection is about and the harness does
    /// not: it writes down what it is handed, on the turn and on the run's failure,
    /// so a repair can start from the failure alone. The second id names no entry
    /// of this session, which the harness neither checks nor drops.
    #[test]
    fn the_entries_a_rejection_is_about_reach_the_run_failure_and_survive_replay() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"an image this model cannot read");
        let request = logged.until_generate();
        let input = input_entries_of(openai_items(&request), request.run_id);
        let about = vec![input[0], ContextEntryId::new(9_000)];
        logged.resume(rejected_turn_about(&request, about.clone()));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        let turn = logged
            .log
            .iter()
            .find_map(|entry| match &entry.event {
                CoreAgentEvent::Turn(TurnEvent::Completed { outcome, .. }) => Some(outcome),
                _ => None,
            })
            .expect("the rejected turn");
        assert!(
            matches!(turn, TurnOutcome::Rejected { entry_ids, .. } if *entry_ids == about),
            "{turn:?}"
        );
        let failed = logged
            .log
            .iter()
            .find_map(|entry| match &entry.event {
                CoreAgentEvent::Run(RunEvent::Failed { failure, .. }) => Some(failure),
                _ => None,
            })
            .expect("the run failure");
        assert_eq!(failed.kind, RunFailureKind::RequestRejected);
        assert_eq!(failed.entry_ids, about);
        assert_eq!(logged.last_run().failure.as_ref(), Some(failed));
        // The input was withdrawn all the same: the failure names it by id only.
        assert!(logged.drive.state().context.entries.is_empty());
        logged.assert_replays(|_| {});
    }

    /// Best effort: a rejection nobody could attribute fails the run just the same.
    #[test]
    fn a_rejection_the_runtime_could_not_attribute_names_no_entries() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        logged.resume(rejected_turn(&request));
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));

        assert_failed_as_rejected(&logged);
        let failure = logged.last_run().failure.as_ref().expect("failure");
        assert!(failure.entry_ids.is_empty());
        logged.assert_replays(|_| {});
    }

    /// A request refused for its size is about no entry in particular, whatever
    /// the runtime attached: compaction answers it, not a repair.
    #[test]
    fn a_context_limit_rejection_carries_no_entries_into_its_turn() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        let mut overflow = rejected_turn_about(&request, vec![ContextEntryId::new(1)]);
        overflow.facts.finish = LlmFinish::ContextLimit;
        logged.resume(overflow);

        let outcome = logged
            .log
            .iter()
            .find_map(|entry| match &entry.event {
                CoreAgentEvent::Turn(TurnEvent::Completed { outcome, .. }) => Some(outcome),
                _ => None,
            })
            .expect("the turn");
        assert!(
            matches!(outcome, TurnOutcome::ContextLimit { .. }),
            "{outcome:?}"
        );
    }

    /// Logs, checkpoints and activity results written before rejections named
    /// their entries have no such field. They decode, and read as naming none.
    #[test]
    fn rejections_recorded_before_entries_were_attributed_decode_as_naming_none() {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.request_run(b"input");
        let request = logged.until_generate();
        let result = rejected_turn_about(&request, vec![ContextEntryId::new(1)]);

        let mut stored = serde_json::to_value(&result).expect("result encodes");
        assert_eq!(stored["rejected_entry_ids"], serde_json::json!([1]));
        stored
            .as_object_mut()
            .expect("result")
            .remove("rejected_entry_ids")
            .expect("field");
        let old: LlmGenerationResult = serde_json::from_value(stored).expect("old result decodes");
        assert_eq!(old, rejected_turn(&request));

        logged.resume(result);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        let mut state = CoreAgentState::new();
        let mut stripped = 0;
        for entry in &logged.log {
            let mut stored = CoreAgentCodec.encode_entry(entry).expect("entry encodes");
            for holder in ["/turn/completed/outcome/rejected", "/run/failed/failure"] {
                let fields = stored.event.payload.pointer_mut(holder);
                if let Some(fields) = fields.and_then(serde_json::Value::as_object_mut) {
                    fields.remove("entry_ids").expect("the field is recorded");
                    stripped += 1;
                }
            }
            let decoded = CoreAgentCodec
                .decode_entry(&stored)
                .expect("old entry decodes");
            crate::apply_event(&mut state, &decoded).expect("old entry reduces");
        }
        assert_eq!(stripped, 2, "the rejected turn and the run failure");
        let failure = state.runs.finished[0].failure.as_ref().expect("failure");
        assert_eq!(failure.kind, RunFailureKind::RequestRejected);
        assert!(failure.entry_ids.is_empty());

        // The same for state carried in a checkpoint or across a workflow restart.
        let mut carried = serde_json::to_value(logged.drive.state()).expect("state encodes");
        carried["runs"]["finished"][0]["failure"]
            .as_object_mut()
            .expect("failure")
            .remove("entry_ids")
            .expect("field");
        let restored: CoreAgentState = serde_json::from_value(carried).expect("old state decodes");
        assert_eq!(restored, state);
    }
}
