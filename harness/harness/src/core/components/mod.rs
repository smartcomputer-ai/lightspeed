//! CoreAgent components.
//!
//! These modules define the built-in agent's closed command/event/state
//! vocabulary plus the domain-local logic that owns those facts.

pub mod attribution;
pub mod code_tool;
pub mod command;
pub mod config;
pub mod context;
pub mod environment;
pub mod error;
pub mod event;
pub mod ids;
pub mod interaction;
pub mod lifecycle;
pub mod llm;
pub mod log;
pub mod model_facts;
pub mod promise;
pub mod run;
pub mod running_command;
pub mod state;
pub mod tooling;
pub mod turn;
pub mod workflow_tool;

pub use attribution::Attribution;
pub use code_tool::*;
pub use command::*;
pub use config::*;
pub use context::{
    ANTHROPIC_MESSAGES_COMPACTION_PROVIDER_KIND, CompactionFailureFloor, CompactionModeSource,
    ContextCompactionPhase, ContextCompactionPlan, ContextCompactionState, ContextCompactionStatus,
    ContextCompactionTrigger, ContextEntry, ContextEntryInput, ContextEntryKind,
    ContextEntrySource, ContextEvent, ContextGenerationMetadata, ContextMessageRole,
    ContextRemovalReason, ContextSnapshot, ContextState, ContextUsageObservation,
    ENTRY_COUNT_COMPACTION_TRIGGER, ENTRY_GUARD_LIMIT, EffectiveCompaction,
    ManualCompactionOutcome, OPENAI_COMPLETIONS_COMPACTION_PROVIDER_KIND,
    OPENAI_RESPONSES_COMPACTION_PROVIDER_KIND, SESSION_IDENTITY_CONTEXT_KEY,
    STANDALONE_COMPACTION_SOURCE, TokenEstimate, TokenEstimateQuality,
    compaction_input_limit_tokens, context_entry_input_from_active, current_catalog_inputs,
    current_context_entry, effective_compaction_policy, is_supersedable_catalog_kind,
    is_superseded_context_entry, validate_external_context_key,
};
pub use environment::EnvironmentEvent;
pub use error::*;
pub use event::*;
pub use ids::*;
pub use interaction::*;
pub use lifecycle::{CoreAgentLifecycleEvent, CoreAgentStatus, LifecycleState};
pub use llm::*;
pub use log::*;
pub use model_facts::{
    ModelInputType, ModelSettingDefaults, RunModelFacts, unreadable_input_message,
};
pub use promise::AwaitOutcome;
pub use promise::{
    MAX_RETAINED_TERMINAL_PROMISES, PROMISE_CANCEL_EFFECT_KIND, PROMISE_CREATE_EFFECT_KIND,
    PROMISE_DETACH_EFFECT_KIND, PROMISE_ID_PREFIX, PROMISE_SETTLE_EFFECT_KIND, Promise,
    PromiseComponentState, PromiseEvent, PromiseId, PromiseIdAllocator, PromiseIdError,
    PromiseOwnership, PromiseResolution, PromiseScope, PromiseSource, PromiseStatus,
    promise_cancel_effect, promise_create_effect, promise_detach_effect, promise_settle_effect,
};
pub use run::{
    AcceptedRun, AcceptedRunEvent, ActiveRun, AwaitMode, AwaitSpec,
    CONTENT_FILTERED_FAILURE_CONTENT, CONTEXT_LIMIT_FAILURE_CONTENT, ContextRecoveryState,
    ENTRY_GUARD_FAILURE_CONTENT, JoinedWorkflowCall, MAX_RETAINED_STEERING_BATCHES,
    MAX_RETAINED_TERMINAL_RUNS, OUTPUT_TRUNCATED_FAILURE_CONTENT,
    PROVIDER_CANCELLED_FAILURE_CONTENT, ParkedToolBatch, PromiseContextEntries,
    RUN_INTERNAL_FAILURE_CONTENT, RunEvent, RunFailure, RunFailureKind, RunRecord,
    RunRequestCommand, RunRequestSource, RunSource, RunStatus, RunTerminalNotifyIntent, RunsState,
    SteeringBatch, TURN_LIMIT_FAILURE_CONTENT, ToolBatchSuspension, ToolBatchUnparkOutput,
    UnparkToolBatchCommand, accumulate_run_usage, content_filtered_failure_ref,
    context_limit_failure_ref, entry_guard_failure_ref, output_truncated_failure_ref,
    provider_cancelled_failure_ref, request_run_submission_digest, run_internal_failure_ref,
    run_record_from_entries, turn_limit_failure_ref,
};
pub use running_command::{
    RUNNING_COMMAND_NOTE_ORIGIN, RUNNING_COMMAND_NOTE_SOURCE, RunningCommandsQuestion,
    harness_written_texts, is_running_command_note,
};
pub use state::*;
pub use tooling::{
    AWAIT_BATCH_CONFLICT_CONTENT, AWAIT_REJECTED_CONTENT, ActiveToolBatch, BuiltinToolSpec,
    CANCELLED_TOOL_RESULT_CONTENT, CompletedToolBatch, EMPTY_SUCCESS_CONTENT,
    ENVIRONMENT_MCP_SERVER_ID, ENVIRONMENT_MCP_TOOL_SEPARATOR, FAILED_WITHOUT_DETAIL_CONTENT,
    FunctionToolSpec, ObservedToolCall, PROMISE_DEADLINE_EXCEEDED_CONTENT,
    ProviderNativeToolExecution, ProviderNativeToolSpec, RECEIVER_CANCELLED_CONTENT,
    RemoteMcpApprovalPolicy, RemoteMcpEnvironment, RemoteMcpExecution, RemoteMcpExposure,
    RemoteMcpToolSpec, ResolvedToolTarget, TOOL_RUNTIME_BOUNDARY_FAILURE_CONTENT, ToolCallResult,
    ToolCallState, ToolCallStatus, ToolChoice, ToolConfigEvent, ToolEvent, ToolExecutionClass,
    ToolExecutionSpec, ToolKind, ToolParallelism, ToolPatch, ToolSpec, ToolingState,
    UNAVAILABLE_TOOL_RESULT_CONTENT, await_batch_conflict_ref, await_rejected_ref,
    cancelled_tool_result_ref, empty_success_ref, failed_without_detail_ref,
    promise_deadline_exceeded_ref, receiver_cancelled_ref, remote_mcp_call_runtime,
    tool_runtime_boundary_failure_ref, tools_frozen, unavailable_tool_result_ref,
    validate_tool_map,
};
pub use turn::{
    LlmFinish, LlmGenerationFacts, LlmGenerationStatus, LlmUsage, PlannedRequestState, TurnEvent,
    TurnOutcome, TurnState, TurnStatus,
};
pub use workflow_tool::{
    AdmittedDeclaredSessionWorkflowTools, BoundWorkflowToolDispatch, DeclaredSessionWorkflowTools,
    MAX_COMPLETION_PROMISES, MAX_IN_FLIGHT_WORKFLOW_TOOL_INVOCATIONS, REPLY_COMPLETION_KEY,
    WORKFLOW_TOOL_EXECUTION_KIND, WORKFLOW_TOOL_INVOKE_EFFECT_KIND, WorkflowEndpointRef,
    WorkflowStartRef, WorkflowToolBinding, WorkflowToolCompletion, WorkflowToolCompletionKeySource,
    WorkflowToolConfigEvent, WorkflowToolDeclaration, WorkflowToolDefinition, WorkflowToolEvent,
    WorkflowToolInvocation, WorkflowToolState, WorkflowToolTarget, completion_promise_source,
    in_flight_limit_message, validate_completion_key, with_completion_deadline,
    workflow_tool_execution_id, workflow_tool_invoke_effect,
};
