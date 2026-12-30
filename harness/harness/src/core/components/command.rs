use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    BlobRef, ConfigOrigin, ContextEntryInput, ContextEntryKey, DeclaredSessionWorkflowTools,
    InteractionResponseCommand, PromiseId, PromiseResolution, RunId, RunRequestCommand,
    SessionConfig, SubmissionId, ToolId, ToolPatch, ToolSpec, UnparkToolBatchCommand,
    WorkflowToolDeclaration, WorkflowToolInvocationId,
};

/// Marks the run of an assignment. A store accepts it only while the assignment is
/// claimed, so nothing else may use the prefix.
pub const SUBAGENT_SUBMISSION_PREFIX: &str = "subagent_run_";
pub const QUEUED_STEERING_SUBMISSION_PREFIX: &str = "internal:queued-steer:";

/// A queued run can be converted only once, regardless of which target wins.
pub fn queued_steering_submission_id(queued_run_id: RunId) -> SubmissionId {
    SubmissionId::new(format!(
        "{QUEUED_STEERING_SUBMISSION_PREFIX}run_{queued_run_id}"
    ))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreAgentCommand {
    OpenSession {
        config: SessionConfig,
        origin: ConfigOrigin,
    },
    /// Trusted declared-session creation path. The lifecycle controller and
    /// independently addressed workflow tools are admitted once, atomically
    /// with the lifecycle open event.
    OpenDeclaredSession {
        config: SessionConfig,
        origin: ConfigOrigin,
        session_universe_id: Uuid,
        workflow_tools: DeclaredSessionWorkflowTools,
    },
    /// Trusted runtime admission for one system-owned workflow-backed tool.
    /// Unlike declared-session declarations, system bindings may be added to
    /// an already-open session and do not imply lifecycle ownership. They are
    /// immutable once admitted; an identical command is an idempotent no-op.
    AdmitSystemWorkflowTool {
        session_universe_id: Uuid,
        declaration: WorkflowToolDeclaration,
    },
    /// Replace the session config with a complete document. The previous
    /// config is not consulted beyond validation (provider and API-kind pinning) and the
    /// revision guard; anything omitted from the document reverts to
    /// defaults. An identical document of the same origin is an idempotent no-op,
    /// and one of another origin is recorded. A busy session refuses either.
    ReplaceSessionConfig {
        #[serde(default)]
        expected_revision: Option<u64>,
        config: SessionConfig,
        origin: ConfigOrigin,
    },
    /// Record that a newer configuration does not fit. The session keeps the one it
    /// has. Allowed whenever a replacement would be.
    RefuseSessionConfig {
        origin: ConfigOrigin,
        message: String,
    },
    ReplaceTools {
        #[serde(default)]
        expected_revision: Option<u64>,
        tools: BTreeMap<ToolId, ToolSpec>,
    },
    PatchTools {
        #[serde(default)]
        expected_revision: Option<u64>,
        patch: ToolPatch,
    },
    UpsertContext {
        #[serde(default)]
        expected_revision: Option<u64>,
        key: ContextEntryKey,
        entry: ContextEntryInput,
    },
    ReplaceContextPrefix {
        #[serde(default)]
        expected_revision: Option<u64>,
        key_prefix: ContextEntryKey,
        entries: BTreeMap<ContextEntryKey, ContextEntryInput>,
    },
    RemoveContext {
        #[serde(default)]
        expected_revision: Option<u64>,
        key: ContextEntryKey,
    },
    /// Replace active entries in place by id, for example to withdraw content
    /// the provider rejects. Ids no longer active, and identical
    /// replacements, are skipped, so retries are no-ops.
    ReplaceContextEntries {
        #[serde(default)]
        expected_revision: Option<u64>,
        entries: BTreeMap<crate::ContextEntryId, ContextEntryInput>,
    },
    CompactContext,
    RequestRun(RunRequestCommand),
    RequestRunSteering {
        run_id: RunId,
        /// Identifies this steering among the run's retained batches, so a retry
        /// lands once.
        submission_id: SubmissionId,
        input: Vec<ContextEntryInput>,
        /// Who asked, as the API boundary attributed the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<crate::Attribution>,
    },
    /// Move queued user input to the named active run in one append.
    SteerFromQueue {
        run_id: RunId,
        queued_run_id: RunId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<crate::Attribution>,
    },
    /// Cancel one run owned by this session. Queued runs are dequeued as
    /// cancelled; the active run enters the normal cancellation funnel; a
    /// terminal or unknown run is an idempotent no-op.
    CancelRun {
        run_id: RunId,
        /// Who asked, as the API boundary attributed the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<crate::Attribution>,
    },
    RespondInteraction(InteractionResponseCommand),
    /// Force the matching active run to `cancelled` regardless of open turn
    /// or tool-batch state. Watchdog/recovery surface: admission is an
    /// idempotent no-op when the run is no longer active.
    ForceCancelRun {
        run_id: RunId,
    },
    /// End the matching active run as failed, kind `Internal`, without planning.
    /// The host admits this when the harness refuses a step of the run from
    /// durable state, so the same state would refuse it on every later attempt.
    /// Open calls are answered and accepted steering is written down in the same
    /// append, so the next run gets a valid request. A run no longer active makes
    /// this an idempotent no-op.
    FailRun {
        run_id: RunId,
        kind: crate::RunFailureKind,
        message_ref: BlobRef,
    },
    UnparkToolBatch(UnparkToolBatchCommand),
    /// Deliver a promise resolution. All transports converge here; a promise
    /// that is already terminal makes this an idempotent no-op
    /// (first-writer-wins).
    ResolvePromise {
        promise_id: PromiseId,
        resolution: PromiseResolution,
    },
    /// The host has looked up what the active run needs, so its first turn can start.
    PrepareRun {
        run_id: RunId,
        /// As on [`crate::RunEvent::Prepared`].
        input: Vec<ContextEntryInput>,
        model_facts: crate::RunModelFacts,
    },
    /// Terminal push-delivery failure for one pushed workflow-tool
    /// invocation: atomically records `WorkflowTool::DeliveryFailed` and
    /// fails every still-pending completion promise of that invocation, so a
    /// dead receiver can never leave an unresolvable promise. Re-admission
    /// with the same error is an idempotent no-op.
    FailWorkflowToolDelivery {
        invocation_id: WorkflowToolInvocationId,
        error_ref: BlobRef,
    },
    /// Terminal start failure for one start-on-call invocation: atomically
    /// records `WorkflowTool::StartFailed` and fails every still-pending
    /// keyed completion promise of that invocation. Re-admission with the
    /// same error is an idempotent no-op.
    FailWorkflowToolStart {
        invocation_id: WorkflowToolInvocationId,
        error_ref: BlobRef,
    },
    OpenCodeToolScope {
        scope: crate::CodeToolScopeSpec,
    },
    AdmitCodeToolCall {
        call: crate::CodeToolCallSpec,
    },
    CompleteCodeToolCall {
        origin: crate::CodeToolOrigin,
        result: crate::ToolInvocationResult,
    },
    DeferCodeToolCall {
        origin: crate::CodeToolOrigin,
        spec: crate::AwaitSpec,
    },
    ResumeCodeToolCall {
        origin: crate::CodeToolOrigin,
        result: crate::ToolInvocationResult,
        claim_observed_at_ms: u64,
        /// As on [`crate::ToolBatchUnparkOutput::AwaitTool`].
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        delivered: Vec<crate::PromiseId>,
    },
    CloseCodeToolScope {
        execution_id: String,
    },
    CloseSession {
        /// Force-cancel the active run and drop queued runs before closing
        /// instead of rejecting on active work.
        #[serde(default)]
        force: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steering_requires_an_explicit_run_target() {
        let command = CoreAgentCommand::RequestRunSteering {
            requested_by: None,
            run_id: RunId::new(7),
            submission_id: SubmissionId::new("steer-1"),
            input: Vec::new(),
        };
        let mut wire = serde_json::to_value(&command).unwrap();
        assert_eq!(
            serde_json::from_value::<CoreAgentCommand>(wire.clone()).unwrap(),
            command
        );
        wire["request_run_steering"]
            .as_object_mut()
            .unwrap()
            .remove("run_id");
        assert!(serde_json::from_value::<CoreAgentCommand>(wire).is_err());
    }
}
