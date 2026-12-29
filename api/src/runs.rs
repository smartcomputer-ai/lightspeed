use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunStartParams {
    pub session_id: SessionId,
    pub source: RunStartSource,
    /// Client-supplied idempotency key, unique per session. Retrying
    /// `session/runs/start` with the same submission id and the same
    /// source/config/terminal notification returns the original run instead
    /// of starting a second one; reusing a submission id with any of those
    /// inputs changed is rejected. The session recognizes it against queued and
    /// active runs and its most recent 256 terminal runs, so a retry older than
    /// that starts a new run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<RunStartConfig>,
    /// Request a terminal emission to the session's immutable
    /// lifecycle controller. It is delivered to a running controller, which may
    /// hear it more than once; others reconcile through `session/runs/read`.
    /// The destination is derived by the gateway; callers supply only the
    /// controller's opaque dedup token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_terminal: Option<RunTerminalNotificationInput>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunListParams {
    pub session_id: SessionId,
    /// Exclusive upper run-id bound from a previous page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunListResponse {
    #[serde(default)]
    pub runs: Vec<RunSummaryView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<RunId>,
    pub has_older_runs: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunReadParams {
    pub session_id: SessionId,
    pub run_id: RunId,
}

/// The projection of one run. A run past the server's detail limit keeps its opening
/// events, so its input renders, and its most recent whole turns, and reports the gap
/// in `earlierEventsOmitted`; `session/events/read` has the rest. Inline message and
/// reasoning text is complete. Tool and catalog previews are bounded; their full bodies
/// remain available through `blobs/read`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunReadResponse {
    pub run: RunView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunTerminalNotificationInput {
    pub token: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RunStartSource {
    Input { items: Vec<InputItem> },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunStartConfig {
    /// Optional model override within the session's provider identity and API
    /// kind. Changing either requires a new session, even before the first run.
    /// Any model on that route may be named, whatever context the session
    /// retains; one the deployment does not allow is refused with
    /// `modelNotAllowed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelConfig>,
    /// Options of the model for this run, in place of the session's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<RunModelOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<RunLimitsConfig>,
}

/// See [`ModelOptions`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunModelOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processing_tier: Option<ModelProcessingTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_use: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunLimitsConfig {
    /// Model turns this run may start, at least 1. If it needs another one, it fails with
    /// `limitExceeded` once its tool calls have results; a final answer on the last allowed
    /// turn completes normally. Omitted, there is no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunStartResponse {
    pub run: RunSummaryView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunCancelParams {
    pub session_id: SessionId,
    pub run_id: RunId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunCancelResponse {
    pub run: RunSummaryView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InteractionsRespondParams {
    pub session_id: SessionId,
    pub responses: Vec<InteractionResponseInput>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InteractionResponseInput {
    pub interaction_id: String,
    pub action: InteractionAction,
    /// Answers keyed by field id. Required with `accept` for each required
    /// field; a decline carries none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, crate::InteractionValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum InteractionAction {
    /// Approve, or answer with `values`.
    Accept,
    /// Reject, or dismiss the question.
    Decline,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InteractionsRespondResponse {
    pub results: Vec<InteractionResponseResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InteractionResponseResult {
    pub interaction_id: String,
    pub status: InteractionResponseStatus,
    /// The run that received a non-blocking response as input: the active run
    /// it steered, or the run it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_to: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<InteractionResponseFailure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum InteractionResponseStatus {
    Responded,
    Failed,
    /// The wait for this response expired while the session may still be holding it.
    /// It can still apply, or lose to another response. Read the session to learn which.
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InteractionResponseFailure {
    pub kind: InteractionResponseFailureKind,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum InteractionResponseFailureKind {
    InvalidId,
    Unknown,
    /// Another response settled it first.
    AlreadySettled,
    /// It ended without a response, as when its run ended.
    Expired,
    Duplicate,
    InvalidNote,
    /// The values do not answer the requested fields.
    InvalidValues,
    Rejected,
    /// The response's outcome could not be read, and the session may be failing.
    Internal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunSteerParams {
    pub session_id: SessionId,
    /// Target only this run, never a later one.
    pub run_id: RunId,
    /// If the target has finished without accepting this input, start an ordinary
    /// run instead. Defaults to false. An uncertain outcome is never a fallback.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enqueue_if_finished: bool,
    /// Instead of items, use this queued user message to steer runId. Requires
    /// stop and control permissions. Omit submissionId and enqueueIfFinished;
    /// retry with the same run IDs. Native conversion is atomic. External agents
    /// must acknowledge steering before the message leaves the queue. If the
    /// acknowledgement is lost, the message may run even if the agent saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_run_id: Option<RunId>,
    /// Explicit steering interrupts a native `await` without cancelling its
    /// promises. Joined calls and blocking interactions still wait. External
    /// agents that support steering inject text into the active prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<InputItem>,
    /// Retry the same target and input with this ID to recover the original
    /// disposition. Reusing the ID for a different request is a conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunSteerResponse {
    /// Steering batch ID. Omitted when the input started a new run instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_id: Option<String>,
    /// The run that accepted the input, including a queued fallback run.
    pub run: RunSummaryView,
}
