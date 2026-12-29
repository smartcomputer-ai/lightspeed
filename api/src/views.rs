use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    /// The installed agent that this session talks to. Absent for a session of Lightspeed's own
    /// agent, and there only is a profile or a configuration without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalSessionView>,
    /// Whether the agent takes user input during its active run. External
    /// sessions acquire this capability when the current agent negotiates it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_steering: bool,
    pub id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Absent when the session is unnamed or the name's origin is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_source: Option<DisplayNameSource>,
    /// Descriptive key/value metadata; empty when none was set.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Whether the session has opened or closed. What it is doing while open is
    /// `activity`, and whether its workflow is still there is `executionFailure`.
    pub lifecycle_status: SessionLifecycleStatus,
    /// Set by `session/read` when the session is still open but its workflow
    /// execution has stopped. Nothing is running and the rest of the view is
    /// the stored log, so `activity` can still say what it last did. Lists do not check
    /// the execution, so a list and a read of the same session can differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_failure: Option<SessionExecutionFailureView>,
    /// What the session is doing now: idle, working on a run, or waiting for
    /// a response to a blocking interaction. Lists carry the same value.
    pub activity: SessionActivity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at_ms: Option<u64>,
    pub retention: SessionRetentionView,
    /// The audience of the session's root: whether it is shared with the
    /// universe, and who created it.
    pub access: ResourceAccessSummary,
    /// True only when the session's integration names a lifecycle controller.
    pub lifecycle_controlled: bool,
    /// Goes up with every change of the session's profile, configuration or environment, or of
    /// an external agent's options. A new revision of the profile doesn't change it.
    pub config_revision: u64,
    /// What somebody chose, as given to `session/start` and `session/config/put`: a profile or
    /// a configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<SessionProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<AgentConfig>,
    /// What the session chose itself, if anything. Where it really works is in its active
    /// configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<SessionEnvironment>,
    /// The model that the session started with. A configuration without a model uses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_model: Option<ModelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_status: Option<SessionConfigStatus>,
    /// What the session's runs really use, with all defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_config: Option<ActiveConfig>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub runs: Vec<RunSummaryView>,
    /// The currently executing run, always present when one exists — the
    /// paged `runs` window can omit it behind newer queued runs, so control
    /// surfaces (steering, status) must read it from here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run: Option<RunSummaryView>,
    /// Every open interaction of the session, oldest first: the blocking ones
    /// holding the active run and the non-blocking ones still awaiting an
    /// answer. Answer them with `session/interactions/respond`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<InteractionView>,
    pub active_context: ContextView,
    #[serde(default)]
    pub active_tools: ActiveToolsView,
    /// Immutable workflow integration. A lifecycle controller indicates external
    /// session ownership; a tools-only integration does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<SessionIntegrationView>,
    /// Sub-agent lineage; absent for root sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SessionOriginView>,
}

/// Bounded run metadata projected from reducer state. Transcript entries and
/// tool payloads are available only from `session/runs/read` or the event
/// stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunSummaryView {
    pub id: RunId,
    pub status: RunStatus,
    pub accepted_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    pub source: RunSummarySourceView,
    /// Provider usage so far. A summary of a run old enough to be read back from the
    /// session's log has none; `session/runs/read` still totals it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<LlmUsageView>,
    /// Open interactions this run raised. A blocking one holds the run; a
    /// non-blocking one may stay open after the run ends.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<InteractionView>,
    /// Why a failed run failed. The message is cut to a preview here, and
    /// `session/runs/read` has all of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<RunFailureView>,
}

/// Why a run failed. `kind` is the harness's classification; `message` is free text
/// for display, and for `requestRejected` the rejection word for word: the
/// provider's own message, or Lightspeed's when it refused to send what the run
/// brought.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunFailureView {
    pub kind: RunFailureKindView,
    pub message: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub message_truncated: bool,
    /// Context entries the rejection is about, when the provider or Lightspeed
    /// could tell. They may no longer be in the active context: input the
    /// rejected request carried for the first time is withdrawn. Omitted when
    /// none could be attributed, and for every kind but `requestRejected`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entry_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RunSummarySourceView {
    /// A detached result, before the run has prepared its input.
    DetachedPromise { promise_id: String },
    Input {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        preview_truncated: bool,
    },
}

/// Integrated-session reads use the same immutable integration document accepted
/// at creation. Per-invocation diagnostics remain in `session/events/read`.
pub type SessionIntegrationView = SessionIntegrationInput;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<ContextCompactionView>,
    pub revision: u64,
    #[serde(default)]
    pub entries: Vec<ContextEntryView>,
}

/// Resolved automatic policy and the currently pending standalone operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextCompactionView {
    /// The mode that applies: the session's, else the default recorded for the
    /// run's model, else standalone. Sessions opened before model defaults keep
    /// the standalone policy written into their settings.
    pub requested_mode: ContextCompactionMode,
    /// Where `requestedMode` came from.
    pub mode_source: ContextCompactionModeSource,
    /// Standalone when the context already holds a window from a native standalone
    /// compaction, whatever was requested.
    pub effective_mode: ContextCompactionMode,
    /// Native APIs are preferred where supported; summaries use the same model route.
    pub effective_strategy: ContextCompactionStrategy,
    pub threshold_source: ContextCompactionThresholdSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_threshold_tokens: Option<u32>,
    /// The active run's input capacity, or the declared limit. While idle with none
    /// declared, what the last generation recorded, so a session that has not run yet
    /// shows no reported capacity: that is resolved for each run as it is prepared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_tokens: Option<u32>,
    pub pending: bool,
    pub queued: bool,
    pub recovery_attempts: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextCompactionMode {
    Disabled,
    ProviderTriggered,
    ProviderStandalone,
}

/// Where the compaction mode that applies came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextCompactionModeSource {
    /// The session's own settings, from its document or profile.
    Session,
    /// The default recorded for the run's model.
    Model,
    /// Neither sets one: engine-managed standalone compaction.
    Engine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextCompactionStrategy {
    Disabled,
    ProviderTriggered,
    ModelSummary,
    NativePreferred,
}

/// Where `compactThresholdTokens` came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextCompactionThresholdSource {
    Disabled,
    /// A `compactThresholdTokens` in the policy that applies, whether the
    /// session's or the model's default.
    Override,
    /// The provider decides, and no threshold is known.
    ProviderDefault,
    /// Four fifths of the input capacity.
    InputCapacity,
    /// No capacity is known, so compaction waits for the provider's overflow error.
    ContextLengthError,
}

/// How an open session's workflow execution stopped. A session that closed
/// normally never reports one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionExecutionFailureView {
    /// The execution failed; its error is in the Temporal workflow history.
    Failed,
    /// The execution was ended from outside, or ended without closing the
    /// session.
    Terminated,
    /// The execution ran past a Temporal timeout.
    TimedOut,
    /// Temporal has no execution for this session, for example after a move to
    /// another namespace, or because a dead one has passed namespace retention.
    /// The next message restarts it, unless it has an integration or a parent.
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunView {
    pub id: RunId,
    pub status: RunStatus,
    /// Authoritative terminal output, retained independently of active context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<crate::ContentRefView>,
    /// Complete visible text derived from `output`; absent for non-text output
    /// or runs without a terminal output. Native metadata stays in the blob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,
    /// When the run left the queue and began executing, derived from the
    /// committed `runStarted` event. Absent while the run is queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// When the run reached a terminal state, derived from its committed
    /// completed, failed, or cancelled event. Absent for non-terminal runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    pub source: RunViewSource,
    #[serde(default)]
    pub entries: Vec<ContextEntryView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_batches: Vec<ToolBatchView>,
    /// Provider token usage summed over the run's completed generations and standalone compactions;
    /// absent until the first operation reports usage. The cached share
    /// (`cachedInputTokens / inputTokens`) is the prompt-cache hit rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<LlmUsageView>,
    /// Open interactions this run raised. A blocking one holds the run; a
    /// non-blocking one may stay open after the run ends.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<InteractionView>,
    /// Why a failed run failed, with its whole message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<RunFailureView>,
    /// This run is past the server's detail limit: `entries` and `toolBatches` hold
    /// its opening and its most recent turns. `session/events/read` has the turns
    /// between them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub earlier_events_omitted: bool,
    /// What was known about the run's model when the run was prepared, and the
    /// defaults it ran with where its session and run left a setting unset.
    /// Omitted when the run recorded none, as for external engines; runs
    /// recorded before the other facts were kept show at most their input
    /// limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_facts: Option<RunModelFactsView>,
}

/// Model facts a run recorded when it started. Later catalog changes
/// apply from the next run on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunModelFactsView {
    /// The input limit known for the run's model. Omitted when unknown, and
    /// when the session declares its own limit for that model, which then
    /// applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit_tokens: Option<u32>,
    /// Input types the model accepts, in the order text, image, pdf. Omitted
    /// when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_types: Option<Vec<ModelInputType>>,
    /// The model's defaults for settings the session and run left unset.
    #[serde(default, skip_serializing_if = "ModelSettingDefaultsView::is_empty")]
    pub defaults: ModelSettingDefaultsView,
}

/// A request a run raised for a response from outside the run. An approval
/// asks for a decision that grants authority; an input request asks for
/// information. A blocking interaction holds its run and expires with it. A
/// non-blocking one stays open after its run ends; an accepted response then
/// reaches the session as input. Anyone allowed to control the session can
/// respond, whether a person, a program or another agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InteractionView {
    pub interaction_id: String,
    /// The run that raised it.
    pub run_id: RunId,
    pub kind: InteractionKind,
    pub blocking: bool,
    pub requested_at_ms: u64,
    pub subject: InteractionSubjectView,
    /// What an accepted response supplies, keyed by field id in `values`.
    /// Empty for a plain decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<InteractionFieldView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum InteractionKind {
    /// A decision that grants authority to act.
    Approval,
    /// Information the run asked for.
    Input,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum InteractionSubjectView {
    /// A permission requested by the environment's external harness.
    ExternalAgent { title: String, options: Vec<String> },

    McpToolCall {
        server_id: String,
        server_label: String,
        tool_name: String,
        arguments_ref: String,
        arguments_preview: String,
    },

    /// A question from the agent. Its fields say what an answer supplies.
    Question { message: String },
}

/// One value an accepted response supplies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InteractionFieldView {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    pub input: InteractionFieldInputView,
}

/// The value a field takes: text is a string, a number a JSON number, a
/// boolean a JSON boolean, and a choice the chosen option's value, or a list
/// of values when `multiple` is set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum InteractionFieldInputView {
    Text {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_length: Option<u32>,
    },
    Number {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        integer: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minimum: Option<serde_json::Number>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        maximum: Option<serde_json::Number>,
    },
    Boolean,
    Choice {
        options: Vec<InteractionChoiceView>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        multiple: bool,
        /// A value outside the options is accepted as the responder's own answer.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_other: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InteractionChoiceView {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// One value of a response: a string, number, boolean, or list of strings,
/// as the field's input type requires.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum InteractionValue {
    Boolean(bool),
    Number(serde_json::Number),
    Text(String),
    List(Vec<String>),
}

/// Provider-reported token usage for generations and compactions, or their sum. Every
/// field is optional because providers report different subsets; counts
/// that a provider reports separately (Anthropic's cache read/write) are
/// folded into `input_tokens` so the field always means "prompt tokens
/// billed on this request, cached or not".
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LlmUsageView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u32>,
    /// Prompt tokens served from the provider's prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u32>,
    /// Prompt tokens written into the provider's prompt cache (Anthropic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RunViewSource {
    /// A detached result, before the run has prepared its input.
    DetachedPromise {
        promise_id: String,
    },
    Input {
        items: Vec<InputItem>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolBatchView {
    pub id: String,
    pub turn_id: String,
    pub status: ToolItemStatus,
    #[serde(default)]
    pub calls: Vec<ToolCallView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallView {
    pub call_id: String,
    /// Admitted registry identity, absent when the model used an unavailable name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_id: Option<String>,
    pub tool_name: String,
    pub arguments_ref: String,
    /// Bounded preview; `argumentsRef` has the full body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub arguments_preview_truncated: bool,
    /// Bounded preview of the model-visible result; `outputRef` has the full body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_ref: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output_preview_truncated: bool,
    /// Bytes of model-visible text the tool produced before the runtime applied its
    /// budget, from the call's `toolCallCompleted` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<u64>,
    /// The runtime cut the model-visible text to its budget, from the call's
    /// `toolCallCompleted` event. This is separate from the preview bound above.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(default)]
    pub is_error: bool,
    pub status: ToolItemStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<ToolEffectView>,
    /// Files the call linked, which the model does not get as input. Media it supplied
    /// is in `media`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ToolAttachmentView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolCallDisplayView>,
    /// When the call was dispatched for execution, from the committed
    /// `toolCallStarted` event. Absent until dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// When the call's terminal result was committed. The window to
    /// `startedAtMs` includes runtime scheduling overhead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    /// Execution milliseconds measured by the runtime around the call body;
    /// the remainder of the started/completed window is overhead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Media the call handed the model (MCP images and documents, file
    /// reads, sub-agent hand-offs), in the order the model saw it. Each item
    /// is also a user-role media entry of the run; fetch bytes with
    /// `blobs/read`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<ToolCallMediaView>,
}

/// One media item a tool call handed the model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallMediaView {
    /// `media:` plus the first twelve hex characters of `blobRef`; what the
    /// model calls this item.
    pub handle: String,
    pub blob_ref: String,
    pub mime: String,
    pub kind: MediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolEffectView {
    pub kind: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub data: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallDisplayView {
    pub group: ToolCallDisplayGroup,
    pub verb: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Coarse activity family of a tool call, chosen by the projection from the
/// tool name. Clients key icons and colours on it; the verb and target carry
/// the specifics. Unknown tools land in `Other`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ToolCallDisplayGroup {
    /// Reads the environment or the web without changing it.
    Explore,
    /// Writes or patches files.
    Edit,
    /// Runs or controls a process.
    Execute,
    /// Orchestrates tool calls in a code-mode script.
    Code,
    /// Calls a tool on an MCP server, through the builtin bridge or a
    /// provider-hosted MCP block.
    Mcp,
    /// Delegates to a sub-agent or waits on one.
    Agent,
    /// Bot-to-bot traffic and a bot's own configuration tools.
    Bot,
    Other,
}

/// The tool step of a context entry whose tool Lightspeed did not schedule: a
/// provider-hosted tool, or a tool an external agent ran. Scheduled tools report
/// through tool batches instead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderContextDisplayView {
    pub summary: ToolCallDisplayView,
    pub tool_name: String,
    pub status: ToolItemStatus,
    #[serde(default)]
    pub is_error: bool,
    /// Absent on an external agent's tool call, whose entry `text` holds them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    /// Absent on an external agent's tool result, whose entry `text` holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Elapsed milliseconds of the call, when the tool's host reported or
    /// observed them. Present only on a finished call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// A source the assistant cited, in the same shape for every provider. The
/// exact provider output stays in a separate opaque context entry for replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CitationView {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_text: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RunStatus {
    Queued,
    Running,
    Parked,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
}

/// The longest media name run input accepts. A media name stays on its run's record
/// after the run ends, so it has to stay small.
pub const MAX_MEDIA_NAME_CHARS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum InputItem {
    Text {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        /// Application-supplied display provenance (1–200 nonblank bytes, no NUL).
        /// The platform uses `user:<id>` for direct human input and `event` for
        /// bot deliveries; other values are allowed. Omitted means unknown.
        /// This metadata is not an authorization identity or model input text.
        origin: Option<String>,
        /// Optional source blob in this universe, retained with the session.
        /// Provenance is metadata, not model input or an authorization identity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance_ref: Option<String>,
        text: String,
    },
    TextRef {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        /// Application-supplied display provenance (1–200 nonblank bytes, no NUL).
        /// The platform uses `user:<id>` for direct human input and `event` for
        /// bot deliveries; other values are allowed. Omitted means unknown.
        /// This metadata is not an authorization identity or model input text.
        origin: Option<String>,
        /// Optional source blob in this universe, retained with the session.
        /// Provenance is metadata, not model input or an authorization identity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance_ref: Option<String>,
        blob_ref: String,
    },
    Media {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        /// Application-supplied display provenance (1–200 nonblank bytes, no NUL).
        /// The platform uses `user:<id>` for direct human input and `event` for
        /// bot deliveries; other values are allowed. Omitted means unknown.
        /// This metadata is not an authorization identity or model input text.
        origin: Option<String>,
        blob_ref: String,
        mime: String,
        kind: MediaKind,
        /// Shown as the item's preview; at most 256 characters, with no NUL.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// A client-owned catalog document: what the model may pick from (a
    /// directory, a roster, a menu), rendered by the client as text. Accepted
    /// only by `session/context/append` under a client key; run input rejects
    /// it. Each changed version appends to the model's history. Earlier
    /// versions keep their positions until compaction covers them.
    Catalog {
        /// Short name shown as the catalog's heading, e.g. "Bot directory".
        /// Cannot contain NUL.
        title: String,
        /// The catalog body, plain text or Markdown.
        text: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum MediaKind {
    Image,
    Audio,
    Document,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextEntryInputView {
    /// Application-supplied display origin, independent of role and insertion source.
    /// `user:<id>` identifies platform composer input; `event` marks bot deliveries.
    /// Other values are allowed; omission means unknown. Not an authorization identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    pub kind: ContextEntryKindView,
    pub content: crate::ContentRefView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Immutable artifact recording this entry's origin or construction.
    pub provenance_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_estimate: Option<TokenEstimateView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ContextEntryKindView {
    Message {
        role: ContextMessageRoleView,
    },
    Instructions,
    /// Runtime or client catalog with a stored text body and independent key.
    Catalog {
        title: String,
    },
    ToolCall {
        call_id: String,
        name: String,
    },
    ToolResult {
        call_id: String,
        is_error: bool,
    },
    ReasoningState,
    ProviderOpaque,
    McpApprovalResponse {
        approve: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextMessageRoleView {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TokenEstimateView {
    pub tokens: u32,
    pub quality: TokenEstimateQualityView,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TokenEstimateQualityView {
    Exact,
    ProviderCounted,
    Estimated,
}

/// A session context entry, faithful to the stored harness entry: keyed,
/// kind-tagged, ref-backed. Keys are a stable extension point — clients
/// reconstruct derived surfaces (e.g. the prompted instruction set via the
/// `instructions.100.prompts` key prefix) by filtering on `key` and fetching
/// original bytes through `blobs/read`. `text` contains complete message and
/// visible reasoning text; tool and catalog bodies use bounded text previews.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextEntryView {
    /// Application-supplied display origin, independent of role and insertion source.
    /// `user:<id>` identifies platform composer input; `event` marks bot deliveries.
    /// Other values are allowed; omission means unknown. Not an authorization identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Unique within the session. An external agent's entry carries its
    /// transcript item id, which the item's live draft also uses.
    pub id: ItemId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub kind: ContextEntryKindView,
    pub content: crate::ContentRefView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Immutable artifact recording this entry's origin or construction. For
    /// an external agent's entry, the agent's native record of the item.
    pub provenance_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Native item identity derived from the payload, when present.
    pub provider_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_estimate: Option<TokenEstimateView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// True when a tool or catalog body's `text` is a bounded prefix. Fetch
    /// its original content through `blobs/read`. Messages and reasoning are full.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub text_truncated: bool,
    /// Tool step of a provider-hosted tool entry, or of an external agent's tool
    /// call or result. Absent for tools Lightspeed scheduled, whose status is in
    /// their tool batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ProviderContextDisplayView>,
    /// Sources this assistant message cites, derived from its own native
    /// payload. Empty for every other entry kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<CitationView>,
    /// Where the entry came from: run input, a steering batch, model output,
    /// a tool result, reasoning state, a context edit, or the runtime. Lets
    /// transcripts render steering distinctly from the run's first input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ContextEntrySourceView>,
    /// For a catalog entry: the earlier version of the same keyed catalog
    /// that this entry updates. The earlier entry stays in context until a
    /// rewrite drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<ItemId>,
    /// For a catalog entry that a newer version has updated: that newer
    /// entry. Present only on state views (`session/read`), where the whole
    /// active context is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<ItemId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ContextEntrySourceView {
    ContextEdit,
    RunInput {
        run_id: RunId,
        input_index: u32,
    },
    Steering {
        run_id: RunId,
        steering_id: String,
        input_index: u32,
    },
    AssistantOutput {
        run_id: RunId,
        turn_id: String,
    },
    InteractionResponse {
        run_id: RunId,
        interaction_id: String,
    },
    Tool {
        run_id: RunId,
        turn_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch_id: Option<String>,
    },
    Reasoning {
        run_id: RunId,
        turn_id: String,
    },
    Runtime {
        label: String,
    },
    /// Produced by an external session's agent during the run: a message,
    /// reasoning, a tool call or a tool result. External runs have no turns.
    ExternalAgent {
        run_id: RunId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ToolItemStatus {
    Requested,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Unavailable,
}

/// A file a completed tool call supplied, linked by name rather than shown to the
/// model. Media a call supplied is in `media` on the call and in context entries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolAttachmentView {
    /// Model-facing alias, resolved against recorded attachments.
    pub handle: String,
    /// Full immutable blob identity; read through the universe-scoped blob API.
    pub blob_ref: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<AttachmentSourceView>,
}

/// Descriptive source, independent of the attachment's immutable content identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentSourceView {
    pub kind: String,
    pub id: String,
    pub path: String,
}
