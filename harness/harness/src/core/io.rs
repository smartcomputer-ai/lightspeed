//! CoreAgent runtime I/O traits and request/result records.
//!
//! These traits are specific to CoreAgent.
//!
//! `LlmGenerationRequest`, `LlmGenerationResult`,
//! `ToolInvocationBatchRequest`, and `ToolInvocationBatchResult` are shared
//! serializable records used by both local and workflow substrates. The
//! `CoreAgentLlm` and `CoreAgentTools` traits are execution adapter traits for
//! local runtimes, tests, and workflow activities. Workflow code that cannot
//! hold `Send + Sync` async adapters should fulfill `CoreAgentAction` values
//! directly instead of implementing these traits inside the workflow.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    AwaitSpec, BlobRef, ContextCompactionRequest, ContextCompactionResult, ContextEntryId,
    ContextEntryInput, ContextEntryKind, EnvironmentId, LlmGenerationFacts, LlmGenerationStatus,
    LlmRequest, PromiseId, PromiseOwnership, PromiseScope, PromiseStatus, RunId, SessionId,
    ToolBatchId, ToolCallId, ToolCallStatus, ToolExecutionSpec, ToolId, ToolName, TurnId,
    WorkflowToolBinding, WorkspaceAttachment,
};

#[async_trait]
pub trait CoreAgentLlm: Send + Sync {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError>;

    /// Activity retries can supersede drafts from an interrupted generation.
    async fn generate_attempt(
        &self,
        request: LlmGenerationRequest,
        _attempt: u32,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        self.generate(request).await
    }

    async fn compact_context(
        &self,
        request: ContextCompactionRequest,
    ) -> Result<ContextCompactionResult, CoreAgentIoError> {
        let _ = request;
        Err(CoreAgentIoError::Failed {
            message: "context compaction runtime unavailable".to_owned(),
        })
    }
}

#[async_trait]
pub trait CoreAgentTools: Send + Sync {
    async fn invoke_batch(
        &self,
        request: ToolInvocationBatchRequest,
    ) -> Result<ToolBatchOutcome, CoreAgentIoError>;

    /// Execute one call of an admitted tool batch.
    ///
    /// The default adapts through [`Self::invoke_batch`] for runtimes that
    /// execute batches as one unit; hosted runtimes override it with a real
    /// per-call path.
    async fn invoke_call(
        &self,
        request: ToolInvocationCallRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let outcome = self.invoke_batch(request.into_batch_request()).await?;
        outcome.completed_result()?.single_result()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmGenerationRequest {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub request: LlmRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmGenerationResult {
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub status: LlmGenerationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_ref: Option<BlobRef>,
    /// The context entries a rejection is about, as far as the runtime could tell:
    /// those it refused to send, or those at the request position the provider's
    /// message cites. Empty when nothing could be attributed, and for every status
    /// but `Rejected`. The harness stores these ids and never interprets them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_entry_ids: Vec<ContextEntryId>,
    pub context_entries: Vec<ContextEntryInput>,
    pub facts: LlmGenerationFacts,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum PromiseSourceCheckResult {
    Pending,
    Resolved { payload_ref: Option<BlobRef> },
    Failed { error_ref: Option<BlobRef> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationBatchRequest {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub batch_id: ToolBatchId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_attachments: Vec<WorkspaceAttachment>,
    /// The machine of the session, and how the agent may use it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<crate::SessionEnvironment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_use: Option<crate::EnvironmentUse>,
    /// The admitted `agents` section for this tool batch. Runtime executors pin
    /// it into sub-agent invocations instead of reconstructing the owning
    /// session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_policy: Option<crate::AgentsConfig>,
    /// What the session can look up, and which machines it can choose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub universe_policy: Option<crate::UniverseConfig>,
    /// Models that the session can ask with `model_call`, by the IDs of `universe_list`.
    #[serde(default, skip_serializing_if = "crate::Selection::is_none")]
    pub models_policy: crate::Selection,
    /// Admitted code-mode grant, pinned before dispatching the script workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_mode_policy: Option<crate::CodeModeConfig>,
    /// First promise id the executors of this dispatch may mint: never below
    /// the batch's own base and always above everything the session has already
    /// minted. A batch-unit dispatch counts up from here across all its calls; a
    /// per-call dispatch gets its own slot (`base + call index`) and may create
    /// at most one promise.
    pub promise_id_base: u64,
    pub calls: Vec<ToolInvocationRequest>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationRequest {
    pub call_id: ToolCallId,
    pub tool_id: Option<ToolId>,
    pub tool_name: ToolName,
    pub arguments_ref: BlobRef,
    /// Original turn inputs for the shared built-in resolver. Provider wire
    /// names and arguments remain on the call; no execution catalog is rebuilt.
    pub builtin: Option<BuiltinToolCallRuntime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_tool: Option<WorkflowToolCallRuntime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promise_control: Option<PromiseControlCallRuntime>,
    /// Runtime MCP routing facts for an injected or search-exposure call,
    /// materialized by the deterministic owner for every dispatch of the
    /// batch; absent for every other tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_mcp: Option<RemoteMcpCallRuntime>,
    /// The commands of this session, for a call that names one of them by its
    /// promise; empty for every other tool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<SessionCommand>,
}

/// A command that was still running when the call that started it returned. The
/// promise names it for the model, and the rest finds it on its machine, also after
/// the session switched to another one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCommand {
    pub promise_id: PromiseId,
    pub environment_id: EnvironmentId,
    pub process_id: String,
    pub command: String,
    pub status: PromiseStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_ref: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_ref: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinToolCallRuntime {
    pub spec: crate::BuiltinToolSpec,
    pub model: crate::ModelSelection,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMcpCallTarget {
    pub server_id: String,
    pub record_revision: u64,
    pub server_label: String,
    pub allowed_tools: Option<Vec<String>>,
    pub approval: crate::RemoteMcpApprovalPolicy,
    /// Present when the target is the MCP servers of the session's machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<crate::RemoteMcpEnvironment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum RemoteMcpCallRuntime {
    Injected {
        target: RemoteMcpCallTarget,
        remote_tool_name: String,
        approval_decision: Option<bool>,
    },
    Search {
        targets: Vec<RemoteMcpCallTarget>,
        approval_decision: Option<bool>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromiseControlKind {
    Cancel,
    Detach,
}

impl PromiseControlKind {
    fn for_tool_id(tool_id: &ToolId) -> Option<Self> {
        match tool_id.as_str() {
            crate::CANCEL_TOOL_ID => Some(Self::Cancel),
            crate::DETACH_TOOL_ID => Some(Self::Detach),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseControlArgumentCall {
    pub call_id: ToolCallId,
    pub kind: PromiseControlKind,
    pub arguments_ref: BlobRef,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseControlArgumentRequest {
    pub version: u32,
    pub calls: Vec<PromiseControlArgumentCall>,
}

impl PromiseControlArgumentRequest {
    pub const VERSION: u32 = 1;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum PromiseControlArgumentCallFacts {
    Parsed {
        call_id: ToolCallId,
        promise_ids: Vec<PromiseId>,
    },
    Invalid {
        call_id: ToolCallId,
    },
}

impl PromiseControlArgumentCallFacts {
    pub fn call_id(&self) -> &ToolCallId {
        match self {
            Self::Parsed { call_id, .. } | Self::Invalid { call_id } => call_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseControlArgumentFacts {
    pub version: u32,
    pub calls: Vec<PromiseControlArgumentCallFacts>,
}

impl PromiseControlArgumentFacts {
    pub const VERSION: u32 = 1;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseControlCallRuntime {
    pub version: u32,
    pub controls: Vec<PromiseControlRuntime>,
}

impl PromiseControlCallRuntime {
    pub const VERSION: u32 = 1;

    pub fn v1(controls: Vec<PromiseControlRuntime>) -> Self {
        Self {
            version: Self::VERSION,
            controls,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseControlRuntime {
    pub promise_id: PromiseId,
    pub state: PromiseControlStateRuntime,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum PromiseControlStateRuntime {
    Unknown,
    Known {
        ownership: PromiseOwnership,
        scope: PromiseScope,
        promise_status: PromiseStatus,
    },
}

/// The command that a call starts. Its name follows from the call, so every attempt
/// means the same command, and so does whoever has to stop it without a result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartedCommand {
    pub environment_id: EnvironmentId,
    pub process_id: String,
}

/// Names one tool call, however often it is repeated. Provider call ids can come up
/// again in later turns, which is what `scope` is for.
pub fn tool_operation_id(scope: &str, call: &ToolInvocationRequest) -> String {
    let identity = format!("{scope}:{}:{}", call.call_id, call.arguments_ref);
    format!(
        "tool-{}",
        BlobRef::from_bytes(identity.as_bytes())
            .as_str()
            .trim_start_matches("sha256:")
    )
}

/// The machine's name for the command that the call `operation_id` starts.
pub fn command_process_id(operation_id: &str) -> String {
    let digest = operation_id.trim_start_matches("tool-");
    format!("cmd-{}", &digest[..digest.len().min(32)])
}

impl ToolInvocationBatchRequest {
    /// The machine and how the agent may use it, if the session has one.
    pub fn machine(&self) -> Option<(&crate::SessionEnvironment, &crate::EnvironmentUse)> {
        self.environment.as_ref().zip(self.environment_use.as_ref())
    }

    /// The scope for [`tool_operation_id`].
    pub fn call_scope(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.session_id, self.run_id, self.turn_id, self.batch_id,
        )
    }

    /// The command that the call at `index` starts. `None` for every other tool.
    pub fn started_command(&self, index: usize) -> Option<StartedCommand> {
        let call = self.calls.get(index)?;
        call.tool_id
            .as_ref()
            .filter(|id| id.as_str() == crate::RUN_PROCESS_TOOL_ID)?;
        Some(StartedCommand {
            environment_id: self.environment.as_ref()?.id(),
            process_id: command_process_id(&tool_operation_id(&self.call_scope(), call)),
        })
    }

    pub fn promise_control_argument_request(&self) -> Option<PromiseControlArgumentRequest> {
        let calls = self
            .calls
            .iter()
            .filter_map(|call| {
                call.tool_id
                    .as_ref()
                    .and_then(PromiseControlKind::for_tool_id)
                    .map(|kind| PromiseControlArgumentCall {
                        call_id: call.call_id.clone(),
                        kind,
                        arguments_ref: call.arguments_ref.clone(),
                    })
            })
            .collect::<Vec<_>>();
        (!calls.is_empty()).then_some(PromiseControlArgumentRequest {
            version: PromiseControlArgumentRequest::VERSION,
            calls,
        })
    }
}

/// Bounded runtime facts needed to execute one call of an admitted tool batch
/// as its own activity.
///
/// The record carries the stable session/run/turn/batch/call identity plus the
/// batch-scoped runtime facts the call needs. Sibling summaries let the
/// execution boundary enforce cross-call batch rules without a batch-level activity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationCallRequest {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub batch_id: ToolBatchId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_attachments: Vec<WorkspaceAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<crate::SessionEnvironment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_use: Option<crate::EnvironmentUse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_policy: Option<crate::AgentsConfig>,
    /// What the session can look up, and which machines it can choose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub universe_policy: Option<crate::UniverseConfig>,
    /// Models that the session can ask with `model_call`, by the IDs of `universe_list`.
    #[serde(default, skip_serializing_if = "crate::Selection::is_none")]
    pub models_policy: crate::Selection,
    /// Admitted code-mode grant, pinned before dispatching the script workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_mode_policy: Option<crate::CodeModeConfig>,
    /// The one promise id this call may mint: the dispatch base plus the
    /// call's index. Slots are unique within a dispatch, and every dispatch
    /// numbers above what earlier ones minted, so no two calls collide.
    pub promise_id_base: u64,
    pub call: ToolInvocationRequest,
    /// Distinct tool identities of the other calls in this dispatch, including
    /// those that wait for the batch activity, for the cross-call batch rules.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sibling_tool_ids: Vec<ToolId>,
    /// Execution policy facts selected from the admitted tool binding.
    #[serde(default)]
    pub execution: ToolExecutionSpec,
}

impl ToolInvocationCallRequest {
    /// The machine and how the agent may use it, if the session has one.
    pub fn machine(&self) -> Option<(&crate::SessionEnvironment, &crate::EnvironmentUse)> {
        self.environment.as_ref().zip(self.environment_use.as_ref())
    }

    /// Rebuild an equivalent single-call batch request for runtimes and
    /// helpers that operate on the batch shape.
    pub fn into_batch_request(self) -> ToolInvocationBatchRequest {
        ToolInvocationBatchRequest {
            session_id: self.session_id,
            run_id: self.run_id,
            turn_id: self.turn_id,
            batch_id: self.batch_id,
            workspace_attachments: self.workspace_attachments,
            environment: self.environment,
            environment_use: self.environment_use,
            agents_policy: self.agents_policy,
            universe_policy: self.universe_policy,
            models_policy: self.models_policy,
            code_mode_policy: self.code_mode_policy,
            promise_id_base: self.promise_id_base,
            calls: vec![self.call],
        }
    }
}

impl ToolInvocationBatchRequest {
    /// Split one call out of this batch request, carrying batch-scoped runtime
    /// facts and the tool identities of its siblings. A sibling with no resolved
    /// tool never triggers a batch rule, and the call itself is excluded by
    /// position, so a second call to the same tool still appears.
    pub fn call_request(
        &self,
        index: usize,
        execution: ToolExecutionSpec,
    ) -> Option<ToolInvocationCallRequest> {
        let call = self.calls.get(index)?.clone();
        let sibling_tool_ids = self
            .calls
            .iter()
            .enumerate()
            .filter(|(sibling_index, _)| *sibling_index != index)
            .filter_map(|(_, sibling)| sibling.tool_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Some(ToolInvocationCallRequest {
            session_id: self.session_id.clone(),
            run_id: self.run_id,
            turn_id: self.turn_id,
            batch_id: self.batch_id,
            workspace_attachments: self.workspace_attachments.clone(),
            environment: self.environment.clone(),
            environment_use: self.environment_use.clone(),
            agents_policy: self.agents_policy.clone(),
            universe_policy: self.universe_policy.clone(),
            models_policy: self.models_policy.clone(),
            code_mode_policy: self.code_mode_policy,
            promise_id_base: self.promise_id_base + index as u64,
            call,
            sibling_tool_ids,
            execution,
        })
    }
}

/// Bounded session-owned facts needed to execute one admitted workflow-tool call.
///
/// This is transient runtime input, not durable session vocabulary. Carrying it
/// on the activity request makes retries use the exact binding and in-flight
/// count observed when the deterministic owner scheduled the batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowToolCallRuntime {
    pub version: u32,
    pub binding: WorkflowToolBinding,
    pub in_flight_invocation_count: u32,
}

impl WorkflowToolCallRuntime {
    pub const VERSION: u32 = 1;

    pub fn v1(binding: WorkflowToolBinding, in_flight_invocation_count: u32) -> Self {
        Self {
            version: Self::VERSION,
            binding,
            in_flight_invocation_count,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationBatchResult {
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub batch_id: ToolBatchId,
    pub results: Vec<ToolInvocationResult>,
}

impl ToolInvocationBatchResult {
    pub fn single_result(self) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let mut results = self.results;
        if results.len() != 1 {
            return Err(CoreAgentIoError::Failed {
                message: format!(
                    "expected exactly one tool invocation result, got {}",
                    results.len()
                ),
            });
        }
        Ok(results.remove(0))
    }
}

/// One runtime MCP call of a batch that must receive a run-owned approval
/// decision before the worker performs any MCP wire I/O.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeMcpApprovalRequest {
    pub call_id: ToolCallId,
    pub subject: crate::InteractionSubject,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ToolBatchOutcome {
    Completed {
        result: ToolInvocationBatchResult,
    },
    Parked {
        batch_id: ToolBatchId,
        call_id: ToolCallId,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        completed_results: Vec<ToolInvocationResult>,
        spec: AwaitSpec,
    },
}

impl ToolBatchOutcome {
    pub fn completed(result: ToolInvocationBatchResult) -> Self {
        Self::Completed { result }
    }

    pub fn completed_result(self) -> Result<ToolInvocationBatchResult, CoreAgentIoError> {
        match self {
            Self::Completed { result } => Ok(result),
            Self::Parked { batch_id, .. } => Err(CoreAgentIoError::Failed {
                message: format!("tool batch {batch_id} parked instead of completing"),
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ToolEffect {
    pub kind: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub data: BTreeMap<String, String>,
    /// Blobs the effect names. They are typed apart from `data` because the log
    /// retains a blob only through a typed ref: a tool edit moves a workspace head
    /// with no snapshot row, and this is what keeps older heads readable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub refs: BTreeMap<String, BlobRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationResult {
    pub call_id: ToolCallId,
    pub status: ToolCallStatus,
    pub output_ref: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_visible_context_entries: Vec<ContextEntryInput>,
    pub error_ref: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<ToolEffect>,
    /// Wall-clock milliseconds the executing runtime spent on this call.
    /// Stamped by the execution activity; carried into the durable
    /// `ToolCallResult` unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Bytes of model-visible text the tool produced before the runtime's
    /// projection budget was applied. Absent for synthetic results and
    /// executors that do not measure. Recorded telemetry only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<u64>,
    /// True when the projection cut the model-visible text to its budget.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

impl ToolInvocationResult {
    pub fn tool_result_context_entry(
        call_id: &ToolCallId,
        status: ToolCallStatus,
        content_ref: BlobRef,
    ) -> ContextEntryInput {
        ContextEntryInput {
            kind: ContextEntryKind::ToolResult {
                call_id: call_id.clone(),
                is_error: status.is_error(),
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
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CoreAgentIoError {
    #[error("core agent I/O failed: {message}")]
    Failed { message: String },
    /// The exact same operation may be retried by the runtime substrate.
    /// Carries only the behavioral decision — provider taxonomy stays in the
    /// client layer. Terminal `Failed` remains the safe default for errors
    /// without explicit transient evidence.
    #[error("core agent I/O failed (retryable): {message}")]
    Retryable {
        message: String,
        retry_after: Option<std::time::Duration>,
    },
    /// The request was refused itself, as invalid or too large, rather than
    /// failing to be served. `message` is the refusal word for word: the
    /// provider's own text, or the runtime's when it knew before any provider
    /// call that the route cannot carry what the run brought. `entry_ids` are the
    /// context entries the refusal is about, empty when the runtime could not
    /// tell. Resending the same request fails the same way, so the runtime
    /// records the rejection instead of retrying.
    #[error("request rejected: {message}")]
    Rejected {
        message: String,
        entry_ids: Vec<ContextEntryId>,
    },
    #[error("provider context limit exceeded: {message}")]
    ContextLimit { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_requests_carry_the_call_runtime_mcp_routing() {
        let mut batch = batch_request_with_calls(&["call_a", "call_b"]);
        let routing = RemoteMcpCallRuntime::Injected {
            target: RemoteMcpCallTarget {
                environment: None,
                server_id: "echo".to_owned(),
                record_revision: 1,
                server_label: "echo".to_owned(),
                allowed_tools: None,
                approval: crate::RemoteMcpApprovalPolicy::Never,
            },
            remote_tool_name: "hello".to_owned(),
            approval_decision: Some(true),
        };
        batch.calls[1].remote_mcp = Some(routing.clone());

        let request = batch
            .call_request(1, ToolExecutionSpec::default())
            .expect("call request");

        assert_eq!(request.call.remote_mcp, Some(routing.clone()));
        assert_eq!(
            request.into_batch_request().calls[0].remote_mcp,
            Some(routing)
        );
    }

    #[test]
    fn tool_batch_single_result_requires_exactly_one_result() {
        let empty = ToolInvocationBatchResult {
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            results: Vec::new(),
        };
        assert!(empty.single_result().is_err());
    }

    fn batch_request_with_calls(call_ids: &[&str]) -> ToolInvocationBatchRequest {
        ToolInvocationBatchRequest {
            session_id: SessionId::new("session-a"),
            run_id: RunId::new(1),
            turn_id: TurnId::new(2),
            batch_id: ToolBatchId::new(3),
            promise_id_base: 1,
            workspace_attachments: Vec::new(),
            environment: Some(crate::SessionEnvironment {
                environment_id: "environment-a".to_owned(),
                directory: None,
            }),
            environment_use: None,
            agents_policy: None,
            universe_policy: None,
            models_policy: Default::default(),
            code_mode_policy: None,
            calls: call_ids
                .iter()
                .map(|call_id| ToolInvocationRequest {
                    builtin: None,
                    call_id: ToolCallId::new(*call_id),
                    tool_id: Some(ToolId::new("tool")),
                    tool_name: ToolName::new("tool"),
                    arguments_ref: BlobRef::from_bytes(call_id.as_bytes()),
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                    commands: Vec::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn call_request_splits_one_call_with_sibling_tool_ids_and_batch_facts() {
        let batch = batch_request_with_calls(&["call_a", "call_b", "call_c"]);

        let request = batch
            .call_request(1, ToolExecutionSpec::default())
            .expect("call request");

        assert_eq!(request.call.call_id, ToolCallId::new("call_b"));
        assert_eq!(request.batch_id, batch.batch_id);
        assert_eq!(request.environment, batch.environment);
        assert_eq!(request.sibling_tool_ids, vec![ToolId::new("tool")]);
        assert!(
            batch
                .call_request(3, ToolExecutionSpec::default())
                .is_none()
        );

        let rebuilt = request.into_batch_request();
        assert_eq!(rebuilt.batch_id, batch.batch_id);
        assert_eq!(rebuilt.calls.len(), 1);
        assert_eq!(rebuilt.calls[0].call_id, ToolCallId::new("call_b"));
    }

    #[test]
    fn sibling_tool_ids_exclude_unresolved_calls_and_repeat_only_once() {
        let mut batch = batch_request_with_calls(&["call_a", "call_b", "call_c", "call_d"]);
        batch.calls[0].tool_id = Some(ToolId::new("tool_b"));
        batch.calls[1].tool_id = Some(ToolId::new("tool_b"));
        batch.calls[2].tool_id = Some(ToolId::new("tool_a"));
        batch.calls[3].tool_id = None;

        let request = batch
            .call_request(1, ToolExecutionSpec::default())
            .expect("call request");

        // The call's own position is excluded, so a second call to its tool shows.
        assert_eq!(
            request.sibling_tool_ids,
            vec![ToolId::new("tool_a"), ToolId::new("tool_b")]
        );
    }

    #[test]
    fn sibling_tool_ids_grow_with_distinct_tools_not_with_the_batch() {
        let ids = (0..32)
            .map(|index| format!("call_{index}"))
            .collect::<Vec<_>>();
        let batch = batch_request_with_calls(&ids.iter().map(String::as_str).collect::<Vec<_>>());

        let request = batch
            .call_request(0, ToolExecutionSpec::default())
            .expect("call request");

        assert_eq!(request.sibling_tool_ids, vec![ToolId::new("tool")]);
    }

    struct BatchOnlyTools;

    #[async_trait]
    impl CoreAgentTools for BatchOnlyTools {
        async fn invoke_batch(
            &self,
            request: ToolInvocationBatchRequest,
        ) -> Result<ToolBatchOutcome, CoreAgentIoError> {
            let results = request
                .calls
                .iter()
                .map(|call| ToolInvocationResult {
                    duration_ms: None,
                    output_bytes: None,
                    truncated: false,
                    call_id: call.call_id.clone(),
                    status: ToolCallStatus::Succeeded,
                    output_ref: Some(call.arguments_ref.clone()),
                    model_visible_context_entries: Vec::new(),
                    error_ref: None,
                    effects: Vec::new(),
                })
                .collect();
            Ok(ToolBatchOutcome::completed(ToolInvocationBatchResult {
                run_id: request.run_id,
                turn_id: request.turn_id,
                batch_id: request.batch_id,
                results,
            }))
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn default_invoke_call_adapts_through_batch_execution() {
        let batch = batch_request_with_calls(&["call_a", "call_b"]);
        let request = batch
            .call_request(0, ToolExecutionSpec::default())
            .expect("call request");

        let result = BatchOnlyTools
            .invoke_call(request)
            .await
            .expect("invoke call");

        assert_eq!(result.call_id, ToolCallId::new("call_a"));
        assert_eq!(result.status, ToolCallStatus::Succeeded);
    }
}

#[cfg(test)]
mod promise_base_tests {
    use super::*;

    fn call(id: &str) -> ToolInvocationRequest {
        ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new(id),
            tool_id: Some(ToolId::new("sleep")),
            tool_name: ToolName::new("sleep"),
            arguments_ref: BlobRef::from_bytes(b"{}"),
            workflow_tool: None,
            promise_control: None,
            remote_mcp: None,
            commands: Vec::new(),
        }
    }

    #[test]
    fn per_call_requests_get_their_own_promise_slot_and_rebuild_the_batch_base() {
        let batch = ToolInvocationBatchRequest {
            session_id: SessionId::new("session-1"),
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            workspace_attachments: Vec::new(),
            environment: None,
            environment_use: None,
            agents_policy: None,
            universe_policy: None,
            models_policy: Default::default(),
            code_mode_policy: None,
            promise_id_base: 7,
            calls: vec![call("a"), call("b"), call("c")],
        };
        let third = batch
            .call_request(2, ToolExecutionSpec::default())
            .expect("third call");
        assert_eq!(third.promise_id_base, 9);
        assert_eq!(third.into_batch_request().promise_id_base, 9);
        assert!(
            batch
                .call_request(3, ToolExecutionSpec::default())
                .is_none()
        );
    }
}
