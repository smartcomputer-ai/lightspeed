use super::*;

/// Longest admitted close-relative automatic-deletion duration: 100 years.
pub const MAX_SESSION_DELETE_AFTER_CLOSE_MS: u64 = 100 * 365 * 24 * 60 * 60 * 1_000;

fn deserialize_optional_nullable_delete_after_close_ms<'de, D>(
    deserializer: D,
) -> Result<Option<Option<u64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<u64>::deserialize(deserializer).map(Some)
}

fn optional_nullable_delete_after_close_ms_schema(
    _: &mut schemars::SchemaGenerator,
) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["integer", "null"],
        "format": "uint64",
        "minimum": 1,
        "maximum": 3153600000000_u64
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionStartParams {
    /// Immutable engine selection. A new session defaults to the Lightspeed core.
    /// A named retry may omit the engine to observe the existing session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<SessionEngineInput>,
    pub session_id: Option<SessionId>,
    /// Cannot contain NUL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Descriptive key/value metadata, applied only when the session is
    /// first created: at most 32 entries, keys 1..=64 bytes, values 1..=256
    /// bytes, no control characters, no `lightspeed.` prefix. It never
    /// affects routing, authority, or selection; filter on it with
    /// `session/list`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Must match the selected engine. External overrides are stored at creation
    /// and applied when the harness conversation runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<SessionConfigDocument>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileSource>,
    /// Root-owned automatic soft deletion measured from close. Absent inherits a
    /// profile default, explicit null keeps the tree, and a duration overrides
    /// the profile.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_nullable_delete_after_close_ms",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(schema_with = "optional_nullable_delete_after_close_ms_schema")]
    pub delete_after_close_ms: Option<Option<u64>>,
    /// Audience of the new session, set atomically with its creation. Absent
    /// means unshared until `session/share`; a retry keeps the original.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<AccessInput>,
    /// Immutable lifecycle controller and workflow tools connecting this session
    /// to outside workflows, admitted only when it is first created, with bound
    /// dispatch stated explicitly. This document is not part of `SessionConfig`
    /// and cannot be changed through `session/config/put`. Retrying an id with an
    /// integration requires the same one, and a session started without one
    /// cannot gain one. Any retry of an integrated session answers
    /// `sessionExecutionStopped` for a stopped workflow execution instead of
    /// restarting it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<SessionIntegrationInput>,
}

/// The external launch is owned and advertised by the selected environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SessionEngineInput {
    Core,
    External {
        environment_id: EnvironmentId,
        agent_id: String,
        /// Absolute path in the environment. Omit to use envd's working directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionEngine {
    #[default]
    Core,
    External,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionIntegrationInput {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_controller: Option<WorkflowEndpointInput>,
    pub tools: Vec<WorkflowToolDeclarationInput>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowEndpointInput {
    pub workflow_id: String,
    pub workflow_kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowToolDeclarationInput {
    pub definition: WorkflowToolDefinitionInput,
    pub target: WorkflowToolTargetInput,
    pub completion: WorkflowToolCompletionInput,
}

/// Lifecycle target of a workflow-backed tool. Bound tools deliver to an
/// existing execution; start tools create an execution from an immutable,
/// CAS-backed recipe for every invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkflowToolTargetInput {
    Bound {
        receiver: WorkflowEndpointInput,
        dispatch: BoundWorkflowToolDispatchInput,
    },
    Start {
        start: WorkflowStartRefInput,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
/// How an invocation of a bound workflow tool reaches its receiver.
pub enum BoundWorkflowToolDispatchInput {
    /// The receiver consumes the invocation from the authorized session log.
    Pull,
    /// The runtime durably emits the invocation to the receiver workflow.
    Push,
}

/// Opaque reference to a workflow-substrate recipe already stored through
/// the blob API. The fingerprint authenticates the exact recipe bytes used
/// by the workflow-start adapter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowStartRefInput {
    pub recipe_format: u32,
    pub recipe_revision: u32,
    pub recipe_ref: String,
    pub recipe_fingerprint: String,
}

/// Completion contract for one workflow-tool invocation. Joined tools park
/// the original call on one runtime-owned reply; Promises exposes handles for
/// model-controlled concurrency.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkflowToolCompletionInput {
    Accepted,
    Joined {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_schema_ref: Option<String>,
        /// Hard deadline for the reply, in milliseconds. Required for a bound
        /// receiver, which has no other way to free a caller it never answers.
        /// A started execution may omit it, because the recovery poll detects
        /// an execution that died.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_after_ms: Option<u64>,
    },
    Promises {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_schema_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_after_ms: Option<u64>,
        max_promises: u32,
        key_source: WorkflowToolCompletionKeySourceInput,
    },
}

/// Declarative promise-key derivation over schema-validated tool arguments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkflowToolCompletionKeySourceInput {
    /// The single reserved `reply` key.
    Reply,
    /// A JSON Pointer to an array of unique completion-key strings.
    StringArray { pointer: String },
    /// A JSON Pointer to an array of objects; the named string field of
    /// every item is its completion key, so the model's own name for a work
    /// item keys that item's promise.
    ArrayItemField { pointer: String, field: String },
    /// A JSON Pointer to an array; keys are `prefix` joined with each item's
    /// zero-based index.
    ArrayIndices { pointer: String, prefix: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowToolDefinitionInput {
    /// The workflow-tool namespace: what invocations and bindings are keyed on. The
    /// registry identity the model sees through `activeTools` is `tool.name`.
    pub workflow_tool_id: String,
    pub schema_revision: u32,
    pub semantic_type: String,
    pub tool: WorkflowToolSpecInput,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowToolSpecInput {
    /// Function name exposed to the model and used as its registry identity.
    pub name: String,
    pub kind: WorkflowToolKindInput,
    #[serde(default)]
    pub parallelism: ToolParallelismView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkflowToolKindInput {
    Function {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description_ref: Option<String>,
        input_schema_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_schema_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_options_ref: Option<String>,
    },
}

/// Current version of every feature block. Omitted versions on input decode
/// to this value; documents read back from a session always carry the pinned
/// version.
pub const CURRENT_FEATURE_VERSION: u32 = 1;

fn default_feature_version() -> u32 {
    CURRENT_FEATURE_VERSION
}

/// Session configuration document.
///
/// Sparse and capability-oriented: an omitted section means defaults, an
/// absent feature is not granted (no tools, no access). The document is
/// replaced whole via `session/config/put`; reads return exactly the stored
/// document, so read-modify-write round-trips.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionConfig {
    /// At creation, omission uses the profile model or universe agentRun
    /// default. On configuration replacement or profile application to an
    /// existing session, omission preserves its current model. Documents read
    /// back from a session always carry the model. Provider identity and API
    /// kind are fixed for the session lifetime. The model name may change at
    /// any time: retained reasoning and compaction state goes to the new model
    /// unchanged, and the provider keeps or drops it. A combination the provider
    /// refuses fails that run as `requestRejected`, and the session stays open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<GenerationConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<LimitsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<FeaturesConfig>,
}

/// Turn-shaping defaults applied to every LLM generation. Per-run overrides
/// ride `session/runs/start`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GenerationConfig {
    /// Omitted, the model's default applies, else the adapter's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Reasoning effort tier as a provider-native string (e.g. "none",
    /// "high", "xhigh", "max"); validated against the model's
    /// `reasoningEfforts` when known, else the API kind's vocabulary. Omitted,
    /// the model's default applies, else the provider's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    /// Whether the model may call several tools in one turn; absent leaves
    /// the provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_use: Option<bool>,
    /// Provider processing class. In session/profile config this becomes the
    /// default for every run; in run config it overrides that run. Currently
    /// supported only by the built-in OpenAI provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processing_tier: Option<ModelProcessingTier>,
}

/// Provider processing class used by session defaults and per-run overrides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModelProcessingTier {
    Standard,
    Fast,
    Flex,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ToolChoice {
    Auto,
    None,
    RequiredAny,
    Specific { tool_id: String },
}

/// Limits applied to every run of the session unless the run sets its own.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LimitsConfig {
    /// Model turns a run may start, at least 1. A run that needs another turn past this fails with `limitExceeded` once its tool calls have results; a final answer on the last allowed turn completes normally. Each run counts from zero, and omission means no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextConfig {
    /// Optional input capacity override for this model route. Omission uses the limit known for the run's model (built-in data, the provider, or the deployment); unknown limits recover from context-length errors. Where a limit is known, a run start or steering holding one text entry over it is refused with `invalidRequest`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit_tokens: Option<u32>,
    /// Omitted, the run's model default applies, else harness-managed standalone compaction, resolved for each run. Disabled permits explicit API compaction but never automatic compaction or context-limit recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionPolicy>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "mode"
)]
pub enum CompactionPolicy {
    /// The engine never compacts on its own, and `session/context/compact` still works.
    /// Once active context reaches 2,000 entries each run fails at its next turn
    /// boundary, until a compaction brings the count down or the policy changes.
    Disabled,
    ProviderTriggered {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compact_threshold_tokens: Option<u32>,
    },
    ProviderStandalone {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compact_threshold_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_tokens: Option<u32>,
    },
}

/// Capability grants. An absent feature is not granted; `{}` grants it with
/// defaults. Every block carries a behavior `version` that pins semantics.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FeaturesConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vfs: Option<VfsFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<WebFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<SubagentsFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_mode: Option<CodeModeFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timers: Option<TimersFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environments: Option<EnvironmentsFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpFeature>,
}

/// Grants the session virtual filesystem. Workspace attachments declare the
/// session-visible namespace and the VFS catalog is surfaced. The file tool
/// surface is derived from the attachments: any attachment installs the read
/// tools, any `edit` attachment adds the write tools, and with the
/// environments feature granted the matching transfer tools appear. `{}`
/// grants a VFS with no attachments, no tools, and no sourcing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VfsFeature {
    #[serde(default = "default_feature_version")]
    pub version: u32,
    /// Absolute VFS tool working directory; absent uses /.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<String>,
    /// Catalog resources exposed in the session's workspace namespace at
    /// disjoint absolute paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<WorkspaceAttachment>,
    /// Prompt-instruction sourcing from the VFS. Absent disables loading;
    /// an empty block discovers conventional attached roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<VfsPromptsConfig>,
    /// Independent VFS skill discovery. Absent disables discovery and removes
    /// its runtime catalog; an empty block discovers conventional attached roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<VfsSkillsConfig>,
}

/// One catalog resource mounted into the session namespace. Exactly one of
/// `workspaceId` and `snapshotRef` names the resource; snapshots are
/// immutable and must be attached with `read` access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceAttachment {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_ref: Option<String>,
    pub access: WorkspaceAccess,
}

/// Per-attachment VFS access; `edit` implies `read`.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceAccess {
    Read,
    Edit,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VfsPromptsConfig {
    /// Absent searches .agents/prompts and .lightspeed/prompts beneath each
    /// workspace attachment. Explicit roots replace these defaults and must be
    /// non-empty absolute paths contained in workspace attachments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roots: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VfsSkillsConfig {
    /// Absent searches .agents/skills and .lightspeed/skills beneath each
    /// workspace attachment. Explicit roots replace these defaults and must be
    /// non-empty absolute paths contained in workspace attachments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub roots: Option<Vec<String>>,
}

/// Grants network access through the web toolset; `fetch` and `search` are
/// independently granted, and a web block granting neither is rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebFeature {
    #[serde(default = "default_feature_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch: Option<WebFetchFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<WebSearchFeature>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebFetchFeature {}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebSearchFeature {
    /// Absent means all domains; an explicit list must be non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_domains: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_domains: Vec<String>,
}

/// Grants JavaScript composition through `code_execute`. Available script tools
/// are the session's ordinary callable tools, optionally narrowed by allowedTools.
/// TypeScript, ambient filesystem/network access, and recursive code execution
/// are unavailable. An empty allowedTools list grants pure computation only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct CodeModeFeature {
    pub version: u32,
    /// Logical tool ids (for example vfs.read_file), not provider wire names.
    /// Absent permits every currently callable grant; an empty list permits none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    /// Total attempt time including input loading, interpreter capacity waits,
    /// JavaScript evaluation, and tool waits; at most 600,000 milliseconds.
    pub timeout_ms: u64,
    /// Interpreter heap, at most 512 MiB.
    pub max_memory_bytes: u64,
    /// Interpreter native stack, at most 8 MiB.
    pub max_stack_bytes: u64,
    /// UTF-8 source bytes, at most 1 MiB.
    pub max_source_bytes: u64,
    /// Pinned callable catalog bytes, at most 8 MiB.
    pub max_catalog_bytes: u64,
    /// Serialized arguments per tool request, at most 8 MiB.
    pub max_request_bytes: u64,
    /// Serialized completion per tool request, at most 8 MiB.
    pub max_result_bytes: u64,
    /// Combined text() output and return value, at most 8 MiB.
    pub max_output_bytes: u64,
    /// Calls per script, at most 1,024.
    pub max_tool_calls: u32,
    /// Concurrent pending calls, at most 64 and no greater than maxToolCalls.
    pub max_outstanding_tool_calls: u32,
}

impl Default for CodeModeFeature {
    fn default() -> Self {
        Self {
            version: default_feature_version(),
            allowed_tools: None,
            timeout_ms: 60_000,
            max_memory_bytes: 64 * 1024 * 1024,
            max_stack_bytes: 1024 * 1024,
            max_source_bytes: 256 * 1024,
            max_catalog_bytes: 1024 * 1024,
            max_request_bytes: 1024 * 1024,
            max_result_bytes: 1024 * 1024,
            max_output_bytes: 1024 * 1024,
            max_tool_calls: 128,
            max_outstanding_tool_calls: 16,
        }
    }
}

/// Grants `agent_run` and `agent_delegate` over the listed profiles and
/// environment agents. Every outstanding assignment counts against the root
/// session's concurrency limit. Nested grants can further narrow the limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentsFeature {
    #[serde(default = "default_feature_version")]
    pub version: u32,
    /// Native delegates available by profile ID.
    #[serde(default)]
    pub agents: Vec<SubagentAgentRef>,
    /// Allow delegation to agents advertised by attached environments with exec or jobs access.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_environment_agents: bool,
    /// A child at depth `d` may spawn only while `d + 1 <= maxDepth`.
    #[serde(default = "default_subagent_max_depth")]
    pub max_depth: u32,
    /// Maximum outstanding assignments across the delegation tree.
    #[serde(default = "default_subagent_max_concurrent")]
    pub max_concurrent: u32,
    /// Per-child run deadline in milliseconds. Omit it for no time limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentAgentRef {
    pub profile_id: ProfileId,
}

/// Identifies an advertised agent on its environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentEnvironmentAgent {
    pub environment_id: EnvironmentId,
    pub agent_id: String,
}

fn default_subagent_max_depth() -> u32 {
    2
}

fn default_subagent_max_concurrent() -> u32 {
    8
}

/// Grants timer promises through the sleep tool plus the base concurrency
/// tools (await/cancel/detach).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TimersFeature {
    #[serde(default = "default_feature_version")]
    pub version: u32,
}

/// Grants session environments. The `environments` list is the allowed set:
/// the session can select, read, and run work only on a listed machine, each
/// with its own access grant and working directory. The installed tool
/// surface is the union of every attachment's grant; a call the active
/// machine's grant does not cover fails at execution, so switching machines
/// never changes the toolset. `{}` grants the feature with no reachable
/// machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentsFeature {
    #[serde(default = "default_feature_version")]
    pub version: u32,
    /// Exposes `environment_list`, `environment_activate`, and
    /// `environment_deactivate` over the attached environments.
    /// `environment_read` is available whenever environments are enabled, and
    /// external API/profile activation remains available when this is false.
    #[serde(default)]
    pub selection: bool,
    /// Independent environment prompt loading; absent disables sourced instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<EnvironmentPromptsConfig>,
    /// Independent environment skill discovery. Absent disables discovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<EnvironmentSkillsConfig>,
    /// The environments this session may use; unique ids, at most one
    /// default, at most one `inherit` (profiles only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub environments: Vec<EnvironmentAttachment>,
}

/// One environment the session may use. Exactly one of `environmentId` and
/// `inherit` identifies the machine. `inherit` is valid only in a profile
/// document applied to a sub-agent: it resolves to the delegating parent's
/// active environment at spawn and is stored on the child as a concrete id.
/// If the parent's environment is also listed explicitly, the explicit
/// attachment wins; if the parent has none, the inherit attachment is dropped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentAttachment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<EnvironmentId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inherit: bool,
    /// Activated when a profile is applied while the session has no active
    /// environment; creation is the trivial case. A `session/config/put` that
    /// changes the default activates it when the put leaves nothing active, and
    /// refuses a default that cannot be selected. Never overrides a live selection,
    /// and an unchanged default never undoes a deliberate deactivation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    pub access: EnvironmentAccess,
    /// Absolute machine working directory for file tools, commands, jobs,
    /// and sources; absent uses the machine's advertised default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<String>,
}

/// Per-attachment environment access, an ordered ladder: `edit` adds file
/// editing to `read`, `exec` adds processes, `jobs` adds durable jobs.
/// Processes can write files regardless of the file-tool level, so
/// read-only files with commands is deliberately not expressible.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentAccess {
    Read,
    Edit,
    Exec,
    Jobs,
}

/// Prompt loading scope resolved on the selected machine, never on the worker.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentPromptsConfig {
    /// Optional source directories, absolute or relative to the environment
    /// working directory. Explicit nonempty lists replace all defaults,
    /// including home roots. Defaults are .agents/prompts and
    /// .lightspeed/prompts under working directory and execution home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub roots: Option<Vec<String>>,
}

/// Skill discovery scope resolved on the selected machine, never on the worker.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentSkillsConfig {
    /// Optional source directories, absolute or relative to the environment
    /// working directory. Explicit nonempty lists replace all defaults,
    /// including home roots. Defaults are .agents/skills and
    /// .lightspeed/skills under working directory and execution home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub roots: Option<Vec<String>>,
}

/// Grants remote MCP tools by declaring attached servers from the universe MCP
/// catalog. Server ids must be unique; an empty list grants no MCP tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpFeature {
    #[serde(default = "default_feature_version")]
    pub version: u32,
    #[serde(default)]
    pub servers: Vec<McpServerAttachment>,
    /// Offers the MCP servers installed on the session's active environment.
    /// Absent offers none. Requires the `environments` feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<EnvironmentMcpConfig>,
}

/// How a session uses the MCP servers its active environment advertises:
/// the stdio servers an operator installed on the machine. They are not in
/// the universe catalog, so exposure and approval are set here for all of
/// them.
///
/// Lightspeed always runs these servers on the environment and calls them
/// itself, so they work with every model provider. A server's process is
/// shared by the session's calls and keeps its state, such as an open browser
/// page, until it has been unused for a while. The next call then starts a
/// new process and tells the model that the earlier state is gone.
///
/// The servers belong to the active environment and need `exec` access to it.
/// Their tools are named `<server>__<tool>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentMcpConfig {
    /// `search`, the default, lets the model find tools on demand and starts
    /// a server only when one is used. `inject` puts every tool into each
    /// request, which starts the servers when a turn begins.
    #[serde(default = "search_exposure")]
    pub exposure: RemoteMcpExposure,
    #[serde(default)]
    pub approval: RemoteMcpApprovalPolicy,
    /// Non-empty subset of the advertised server names offered to this
    /// session; absent offers every advertised server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub servers: Option<Vec<String>>,
}

fn search_exposure() -> RemoteMcpExposure {
    RemoteMcpExposure::Search
}

/// A selected universe MCP server. Its catalog record owns connection,
/// execution, exposure, approval, and auth; the attachment may only narrow the
/// record's tool allowlist for this session. A request that newly names a
/// server it cannot resolve is refused. Once attached, or when brought in by a
/// profile, a server that is disabled, deleted, or otherwise unusable is left out
/// of later runs and the model is told, so a catalog action never stops the
/// session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerAttachment {
    pub server_id: String,
    /// Non-empty subset of the record's allowed tools exposed to this
    /// session, under both injection and search; absent exposes the record's
    /// full allowlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionStartResponse {
    pub session: SessionMutationView,
}

/// Compact acknowledgement returned by session mutations. Call
/// `session/read` when the complete current-state summary is needed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionMutationView {
    pub id: SessionId,
    pub lifecycle_status: SessionLifecycleStatus,
    pub activity: SessionActivity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_cursor: Option<EventCursor>,
    pub config_revision: u64,
    pub context_revision: u64,
}

/// Replace the configuration of an idle session. For core sessions, an
/// absent feature is revoked and an omitted model preserves the current model.
/// For external sessions, removing an option releases the override. The harness
/// determines its effective value and can retain its current setting.
/// Putting an identical document leaves the revision untouched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigPutParams {
    pub session_id: SessionId,
    /// Checked against the session's current config revision when present;
    /// absent replaces unconditionally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_config_revision: Option<u64>,
    pub config: SessionConfigDocument,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigPutResponse {
    pub session: SessionMutationView,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ActiveToolsView {
    pub revision: u64,
    #[serde(default)]
    pub tools: Vec<ToolView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolView {
    pub tool_id: String,
    pub kind: ToolKindView,
    #[serde(default)]
    pub parallelism: ToolParallelismView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ToolKindView {
    /// Code-owned definition; names and schemas are resolved for each turn.
    Builtin { settings: serde_json::Value },
    Function {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description_ref: Option<String>,
        input_schema_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_schema_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_options_ref: Option<String>,
    },
    ProviderNative {
        api_kind: String,
        native_tool_ref: String,
        execution: ProviderNativeToolExecutionView,
    },
    RemoteMcp {
        server_id: String,
        server_label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_tools: Option<Vec<String>>,
        #[serde(default)]
        approval: RemoteMcpApprovalPolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ProviderNativeToolExecutionView {
    #[default]
    ProviderHosted,
    ClientEffect,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ToolParallelismView {
    Exclusive,
    #[default]
    ParallelSafe,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextCompactParams {
    pub session_id: SessionId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextCompactResponse {
    pub session: SessionMutationView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextAppendParams {
    pub session_id: SessionId,
    pub entries: Vec<ContextAppendEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextAppendEntry {
    /// Stable client-chosen context key, which names one entry. Re-sending
    /// the key with the same content is a no-op, so a retry lands once. With
    /// different content the earlier entry leaves active context and the new
    /// one goes last under a new id; a catalog keeps the earlier version
    /// rendered and supersedes it instead.
    /// `run`, `run.*`, `runtime`, and `runtime.*` are reserved for the runtime.
    pub key: String,
    pub item: InputItem,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextAppendResponse {
    pub context_revision: u64,
    pub results: Vec<ContextAppendResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextAppendResult {
    pub key: String,
    pub status: ContextAppendStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<ContextEntryInputView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<InputAdmissionFailureView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextAppendStatus {
    Applied,
    Unchanged,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InputAdmissionFailureView {
    pub kind: InputAdmissionFailureKind,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum InputAdmissionFailureKind {
    UnsupportedMedia,
    BlobMissing,
    AdmissionRejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextRemoveParams {
    pub session_id: SessionId,
    /// Active context keys to remove. Removing a key that is already absent
    /// is a per-key no-op (`absent`), so retries are idempotent. Keys under
    /// reserved namespaces (`run`, `run.*`, `runtime`, `runtime.*`) are rejected
    /// request-level.
    pub keys: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextRemoveResponse {
    pub context_revision: u64,
    pub results: Vec<ContextRemoveResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextRemoveResult {
    pub key: String,
    pub status: ContextRemoveStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<InputAdmissionFailureView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextRemoveStatus {
    Removed,
    Absent,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextReplaceParams {
    pub session_id: SessionId,
    pub entries: Vec<ContextReplaceEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextReplaceEntry {
    /// The active entry to replace, by the `id` that `session/read` lists in
    /// `activeContext`. Only tool results and user messages can be replaced,
    /// and the entry keeps its kind: a tool result takes only text.
    pub entry_id: ItemId,
    pub item: InputItem,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextReplaceResponse {
    pub context_revision: u64,
    pub results: Vec<ContextReplaceResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextReplaceResult {
    pub entry_id: ItemId,
    pub status: ContextReplaceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<InputAdmissionFailureView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextReplaceStatus {
    Replaced,
    /// The entry already holds this content.
    Unchanged,
    /// Not in active context, so retries after a removal are no-ops.
    Absent,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionReadParams {
    pub session_id: SessionId,
    /// Newest run summaries to include. Values above the server maximum are
    /// clamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_limit: Option<u32>,
}

/// Filters for `session/list`. An unknown field is refused, so a misspelled
/// filter fails rather than returning a wider list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionListParams {
    /// Opaque cursor from the previous page's `nextCursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Only closed sessions (`true`), or only new and open ones (`false`).
    /// Absent lists both. Every filter here narrows the list, and an absent
    /// one does not filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<bool>,
    /// Only work whose root a lifecycle controller owns (`true`), or work no
    /// controller owns (`false`); sub-agents follow their root. Absent lists
    /// both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_controlled: Option<bool>,
    /// Only sub-agent sessions (`true`), or only root sessions (`false`).
    /// Absent lists both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<bool>,
    /// Only sub-agent sessions this session delegated directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    /// Only these root sessions and all their sub-agents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trees: Vec<SessionId>,
    /// Only sessions matching every entry (AND semantics). A non-empty value
    /// requires an exact key/value pair; an empty value requires key presence.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Only sessions whose root is shared with the universe or was created
    /// by this actor: what that actor sees as a non-administrator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_to: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionListResponse {
    #[serde(default)]
    pub sessions: Vec<SessionSummaryView>,
    /// Present when more sessions exist past this page. Ordering is most
    /// recently updated first; pages can drift under concurrent activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Who chose the session's current display name, independent of its creator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DisplayNameSource {
    User,
    Agent,
    System,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummaryView {
    #[serde(default)]
    pub engine: SessionEngine,
    /// Monotonic revision of visible summary fields; log-only appends do not advance it.
    #[serde(default)]
    pub revision: u64,
    #[serde(flatten)]
    pub details: SessionSummaryDetails,
    pub id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Absent when the session is unnamed or the name's origin is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_source: Option<DisplayNameSource>,
    /// Descriptive key/value metadata; empty when none was set.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    pub lifecycle_status: SessionLifecycleStatus,
    /// What the session is doing now: idle, working on a run, or waiting for
    /// a response to a blocking interaction.
    pub activity: SessionActivity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at_ms: Option<u64>,
    pub retention: SessionRetentionView,
    /// True only when the session's integration names a lifecycle controller.
    pub lifecycle_controlled: bool,
    /// Sub-agent lineage; absent for root sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SessionOriginView>,
    /// The audience of the session's root: whether it is shared with the
    /// universe, and who created it.
    pub access: ResourceAccessSummary,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// What a session is doing now. A queued run counts as idle until it starts;
/// a closed session is idle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionActivity {
    #[default]
    Idle,
    /// A run has started and not yet ended.
    Working,
    /// The active run is parked on blocking interactions: it needs a response.
    Waiting,
}

/// Effective tree-owned retention for a session. Delegated children name their
/// owning root and project that root's policy and deadline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRetentionView {
    pub root_session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_after_close_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_at_ms: Option<u64>,
}

/// Typed provenance of a delegated (sub-agent) session: who created it,
/// under which root, at what depth, and the effective limits it was spawned
/// with. Provenance, never ownership — the child is an ordinary session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionOriginView {
    pub kind: SessionOriginKind,
    pub parent_session_id: SessionId,
    pub parent_run_id: RunId,
    /// Nearest ancestor without an origin; root-scoped limits count every
    /// session naming this root.
    pub root_session_id: SessionId,
    /// Absolute depth from the root; a root's direct child is 1.
    pub depth: u32,
    /// The workflow-tool invocation that created the child.
    pub invocation_id: String,
    pub agent: SubagentAgentPin,
    pub limits: SubagentLimitsView,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionOriginKind {
    Subagent,
}

/// The delegate selected when the child was created. Native children pin a
/// profile revision. External children pin the named environment agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SubagentAgentPin {
    Profile {
        #[serde(rename = "profileId")]
        profile_id: ProfileId,
        revision: u64,
    },
    External {
        external: SubagentEnvironmentAgent,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SubagentLimitsView {
    pub max_depth: u32,
    pub max_concurrent: u32,
    /// Absent when a child's run has no time limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_timeout_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionLifecycleStatus {
    New,
    Open,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRenameParams {
    pub session_id: SessionId,
    /// New display name; absent clears it. Cannot contain NUL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRenameResponse {
    pub session: SessionSummaryView,
}

/// Replace a session's metadata with a complete map (the same bounds as
/// `session/start`). Record-only: it does not touch the event log or
/// `updatedAtMs`. There is no merge form; read, edit, and put.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetadataPutParams {
    pub session_id: SessionId,
    /// The complete new map; empty clears it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetadataPutResponse {
    pub session: SessionSummaryView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRetentionPutParams {
    pub session_id: SessionId,
    /// Positive duration enables automatic tree soft deletion; null disables it.
    #[serde(deserialize_with = "deserialize_required_delete_after_close_ms")]
    #[schemars(
        required,
        schema_with = "required_nullable_delete_after_close_ms_schema"
    )]
    pub delete_after_close_ms: Option<u64>,
}

fn deserialize_required_delete_after_close_ms<'de, D>(
    deserializer: D,
) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<u64>::deserialize(deserializer)
}

fn required_nullable_delete_after_close_ms_schema(
    _: &mut schemars::SchemaGenerator,
) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["integer", "null"],
        "format": "uint64",
        "minimum": 1
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRetentionPutResponse {
    pub session: SessionSummaryView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionDeleteParams {
    pub session_id: SessionId,
    /// Hide sessions while retaining records, events, checkpoints and blob roots.
    /// False (the default) permanently deletes them without prior soft deletion.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub soft_delete: bool,
    /// Delete delegated descendants too. False requires the target to be a
    /// closed retention-tree leaf.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cascade: bool,
    /// Atomically require every selected session's audience to be shared.
    /// Delegating services use this guard for operators deleting shared work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionDeleteResponse {
    pub session: SessionSummaryView,
    pub deleted_session_count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionReadResponse {
    pub session: SessionView,
    /// Exclusive upper run-id bound for `session/runs/list`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_cursor: Option<RunId>,
    pub has_older_runs: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionEventDirection {
    #[default]
    Forward,
    Backward,
}

impl SessionEventDirection {
    pub fn is_forward(&self) -> bool {
        *self == Self::Forward
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionEventsReadParams {
    pub session_id: SessionId,
    /// Forward reads follow `after`; backward reads select the latest window
    /// below `before` (or the current head when absent). Both return events
    /// chronologically. Backward reads do not replay reducer state.
    #[serde(default, skip_serializing_if = "SessionEventDirection::is_forward")]
    pub direction: SessionEventDirection,
    /// Exclusive upper sequence bound for backward reads only. Must be positive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<EventCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<EventCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Forward reads only. Long-poll: when no events exist past `after`, hold the request until
    /// one lands or this many milliseconds elapse, then return a normal
    /// (possibly empty) page. Zero or absent preserves immediate return.
    /// Values above the server cap are clamped, not rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionEventsReadResponse {
    /// Events are always chronological, including backward pages. A page may
    /// begin inside a run or tool batch; clients must retain continuation state.
    #[serde(default)]
    pub events: Vec<SessionEventView>,
    /// Forward: pass as `after`. Backward: pass as `before` to fetch older
    /// history; absent when the beginning is reached. Never use a backward
    /// continuation to advance a forward live cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<EventCursor>,
    /// Backward reads fence the head before reading. The initial backward
    /// page's head is the starting `after` cursor for live forward reads.
    /// An empty backward read returns sequence zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_cursor: Option<EventCursor>,
    /// No more events in the requested direction at the time of this read.
    /// This does not imply that the session is closed.
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRestartParams {
    pub session_id: SessionId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRestartResponse {
    pub session: SessionMutationView,
    /// A new execution started. False when one was already running.
    pub restarted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionCloseParams {
    pub session_id: SessionId,
    /// Cancel the active run and drop queued runs instead of rejecting on
    /// active work. Recovers sessions whose workflow no longer exists (e.g.
    /// after an operator terminate) by reconciling the session log directly. A
    /// session that never opened has no log to close, so it is removed and the
    /// call answers `notFound`.
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionCloseResponse {
    pub session: SessionMutationView,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EventCursor {
    pub seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionEventView {
    pub cursor: EventCursor,
    pub session_id: SessionId,
    pub observed_at_ms: u64,
    pub joins: EventJoinsView,
    pub kind: SessionEventKindView,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EventJoinsView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Client submission identifier, when present. Run and steering acceptance
    /// events expose this join so clients can match local input to its accepted
    /// run or steering identifier without comparing message text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<String>,
}

/// Bounded lifecycle telemetry for a session-owned code tool execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CodeToolProgressPhase {
    ScopeOpened,
    CallAdmitted,
    CallDeferred,
    CallCompleted,
    ScopeClosed,
}

/// What the supervisor observed about an external session's agent process.
/// Diagnostic only: the transcript and the run lifecycle never depend on it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ExternalAgentDiagnosticView {
    InstanceStarted,
    InstanceStopped,
    /// The instance ended without being asked to stop.
    InstanceLost {
        reason: String,
    },
    CapabilitiesNegotiated {
        load_session: bool,
        supports_steering: bool,
    },
    /// The instance opened a new agent conversation or restored the recorded one.
    ConversationBound {
        conversation_id: String,
        restored: bool,
    },
    /// A command was written to the agent.
    CommandDispatched {
        operation_id: String,
        /// Passive agent notes omitted from this prompt due to its delivery limits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_message_warning: Option<String>,
    },
    /// Agent output between these journal positions was lost; open items were
    /// committed as they stood.
    JournalGap {
        from: u64,
        through: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SessionEventKindView {
    /// A passive agent note recorded for a future prompt in this external session.
    ExternalAgentMessageAccepted {
        entry: Box<ContextEntryView>,
    },
    /// Conversation content of an external session, in the entry shapes native
    /// sessions use: the run's input and accepted steering as user messages, and
    /// the agent's messages, reasoning, tool calls and tool results, each coalesced
    /// and final. Entry sources tie every entry to its run. A tool call or result
    /// carries its status, activity display and duration in `display`. External
    /// runs have no turns or tool batches, so no `toolBatch*` or `toolCall*`
    /// events accompany these entries.
    ExternalEntriesCommitted {
        entries: Vec<ContextEntryView>,
    },
    /// A supervised harness started a session on an environment.
    ExternalSessionOpened {
        environment_id: EnvironmentId,
        agent_id: String,
        driver: String,
        cwd: Option<String>,
    },
    /// Supervision of the agent process that serves this external session.
    ExternalAgentDiagnostic {
        instance_id: String,
        diagnostic: ExternalAgentDiagnosticView,
    },
    /// The external agent's conversation can no longer be loaded, so the
    /// session cannot continue it. Final: runs already accepted fail with
    /// `conversationLost`, and new runs are refused with the error kind
    /// `conversationLost`. The session stays readable and closable.
    ExternalConversationLost {
        reason: String,
    },

    SessionOpened {
        model: Option<ModelConfig>,
    },
    SessionConfigChanged {
        model: Option<ModelConfig>,
        revision: u64,
    },
    WorkflowToolsConfigured {
        lifecycle_controller_workflow_kind: Option<String>,
        creation_fingerprint: String,
        workflow_tool_ids: Vec<String>,
    },
    /// One system-owned workflow-backed tool was durably admitted without
    /// assigning lifecycle ownership to the session.
    SystemWorkflowToolConfigured {
        workflow_tool_id: String,
        binding_fingerprint: String,
    },
    WorkflowToolInvoked {
        invocation_id: String,
        workflow_tool_id: String,
        semantic_type: String,
        schema_revision: u32,
        binding_fingerprint: String,
        run_id: RunId,
        turn_id: String,
        batch_id: String,
        call_id: String,
        arguments_ref: String,
        /// Keyed completion promises created atomically with the
        /// invocation; absent for accepted invocations.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        completion_promises: Option<std::collections::BTreeMap<String, String>>,
    },
    WorkflowToolDeliveryFailed {
        invocation_id: String,
        error_ref: String,
    },
    /// Durable start intent for a start-on-call workflow tool. There is no
    /// successful started event; the deterministic execution id makes the
    /// start replay-safe.
    WorkflowToolStartRequested {
        invocation_id: String,
        workflow_tool_id: String,
        semantic_type: String,
        schema_revision: u32,
        binding_fingerprint: String,
        run_id: RunId,
        turn_id: String,
        batch_id: String,
        call_id: String,
        arguments_ref: String,
        /// System-derived deterministic execution id of the started plugin
        /// workflow.
        execution_id: String,
        /// Keyed completion promises created atomically with the start
        /// intent.
        completion_promises: std::collections::BTreeMap<String, String>,
    },
    WorkflowToolStartFailed {
        invocation_id: String,
        error_ref: String,
    },
    SessionClosed,
    RunAccepted {
        run_id: RunId,
        submission_id: Option<String>,
        source: RunAcceptedSourceView,
        /// Who asked, as the API boundary attributed the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<Attribution>,
    },
    RunStarted {
        run_id: RunId,
    },
    /// A detached result has been materialized as input for the running model.
    RunPrepared {
        run_id: RunId,
        input: Vec<ContextEntryInputView>,
    },
    RunSteeringAccepted {
        run_id: RunId,
        steering_id: String,
        input: Vec<ContextEntryInputView>,
        /// Who asked, as the API boundary attributed the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<Attribution>,
    },
    RunCancellationRequested {
        run_id: RunId,
        /// Who asked, as the API boundary attributed the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<Attribution>,
    },
    /// The run raised an interaction. `interaction` is as it appears in
    /// `pendingInteractions`.
    InteractionRequested {
        run_id: RunId,
        interaction: InteractionView,
    },
    /// The run waits on its blocking interactions.
    InteractionRunParked {
        run_id: RunId,
    },
    /// No blocking interaction remains and no batch holds the run parked, so it
    /// is working again even if no other event follows for a while.
    InteractionRunUnparked {
        run_id: RunId,
    },
    /// `run_id` is the run that raised the interaction, which for a
    /// non-blocking interaction may have ended.
    InteractionResponded {
        run_id: RunId,
        interaction_id: String,
        action: InteractionAction,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        values: BTreeMap<String, InteractionValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        responded_by: Option<Attribution>,
    },
    /// The interaction ended without a response, as when its run ended.
    InteractionExpired {
        run_id: RunId,
        interaction_id: String,
    },
    RunCompleted {
        run_id: RunId,
        output: Option<crate::ContentRefView>,
    },
    /// The run ended in failure. `kind` is the harness's classification;
    /// `message` is free text for display, and for `requestRejected` the
    /// rejection word for word: the provider's own message, or Lightspeed's when
    /// it refused to send what the run brought.
    RunFailed {
        run_id: RunId,
        kind: RunFailureKindView,
        message: String,
        /// Context entries the rejection is about, when the provider or
        /// Lightspeed could tell. They may no longer be in the active context:
        /// input the rejected request carried for the first time is withdrawn.
        /// Omitted when none could be attributed, and for every kind but
        /// `requestRejected`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        entry_ids: Vec<String>,
    },
    RunCancelled {
        run_id: RunId,
        /// Who cancelled a run that had not started; a started run records
        /// its requester on the cancellation request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<Attribution>,
    },
    PromiseCreated {
        promise_id: String,
        source: PromiseSourceKind,
    },
    PromiseResolved {
        promise_id: String,
        payload_ref: Option<String>,
    },
    PromiseFailed {
        promise_id: String,
        error_ref: Option<String>,
    },
    PromiseCancelled {
        promise_id: String,
    },
    PromiseDetached {
        promise_id: String,
    },
    TurnStarted {
        run_id: RunId,
        turn_id: String,
    },
    TurnPlanned {
        run_id: RunId,
        turn_id: String,
    },
    TurnGenerationRequested {
        run_id: RunId,
        turn_id: String,
    },
    TurnGenerationCompleted {
        run_id: RunId,
        turn_id: String,
        status: TurnGenerationStatus,
        /// Provider token usage for this generation, including the
        /// prompt-cache read/write counts, when the provider reported it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<LlmUsageView>,
    },
    TurnCompleted {
        turn_id: String,
    },
    /// The run was cancelled while this turn was open; the turn ended without
    /// a generation result.
    TurnCancelled {
        run_id: RunId,
        turn_id: String,
    },
    ContextEntriesApplied {
        base_revision: u64,
        revision: u64,
        entries: Vec<ContextEntryView>,
    },
    ContextEntriesRemoved {
        base_revision: u64,
        revision: u64,
        entry_ids: Vec<ItemId>,
        reason: ContextRemovalReason,
    },
    /// Active entries replaced in place by id (`session/context/replace`).
    /// Each keeps its id, position, and kind; the replaced content stays in
    /// the event history.
    ContextEntriesReplaced {
        base_revision: u64,
        revision: u64,
        entries: Vec<ContextEntryView>,
    },
    ContextKeysRemoved {
        base_revision: u64,
        revision: u64,
        keys: Vec<String>,
    },
    ContextKeyPrefixReplaced {
        base_revision: u64,
        revision: u64,
        key_prefix: String,
        entries: Vec<ContextEntryView>,
    },
    /// A compaction was asked for while something else held the context. It waits
    /// for a safe boundary, where `contextCompactionRequested` follows, and the
    /// context revision does not move until then.
    ContextCompactionQueued {
        base_revision: u64,
    },
    ContextCompactionRequested {
        base_revision: u64,
        revision: u64,
        trigger: ContextCompactionTrigger,
    },
    ContextCompactionFinished {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<LlmUsageView>,
        #[serde(default)]
        calls: u32,
        base_revision: u64,
        revision: u64,
        status: ContextCompactionStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_ref: Option<String>,
    },
    SkillCatalogSet {
        catalog_ref: Option<String>,
    },
    ToolsReplaced {
        base_revision: u64,
        revision: u64,
    },
    ToolsPatched {
        base_revision: u64,
        revision: u64,
        upserted: Vec<String>,
        removed: Vec<String>,
    },
    ActiveEnvironmentChanged {
        environment_id: Option<EnvironmentId>,
    },
    ToolBatchStarted {
        run_id: RunId,
        turn_id: String,
        batch_id: String,
        calls: Vec<ToolCallEventView>,
    },
    ToolCallStarted {
        run_id: RunId,
        turn_id: String,
        batch_id: String,
        call_id: String,
    },
    /// One tool call finished. `output_bytes` is the size of the
    /// model-visible text the tool produced before the runtime's projection
    /// budget was applied, absent for synthetic results; `truncated` is true
    /// when that budget cut it.
    ToolCallCompleted {
        run_id: RunId,
        turn_id: String,
        batch_id: String,
        call_id: String,
        status: ToolItemStatus,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        effects: Vec<ToolEffectView>,
        /// Files the call linked. Media it supplied arrives as context entries.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<ToolAttachmentView>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_bytes: Option<u64>,
        #[serde(default)]
        truncated: bool,
    },
    ToolBatchParked {
        run_id: RunId,
        turn_id: String,
        batch_id: String,
    },
    ToolBatchUnparked {
        run_id: RunId,
        turn_id: String,
        batch_id: String,
    },
    ToolBatchCompleted {
        run_id: RunId,
        turn_id: String,
        batch_id: String,
    },
    /// Progress of a code tool execution. This preserves the contiguous session
    /// event cursor without projecting internal scope bindings or payloads as
    /// conversational tool calls.
    CodeToolProgress {
        execution_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        phase: CodeToolProgressPhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ToolItemStatus>,
    },
}

/// Where a promise's answer comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PromiseSourceKind {
    Timer,
    Workflow,
}

/// How a generation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TurnGenerationStatus {
    Succeeded,
    Failed,
    /// The request was rejected instead of served, by the provider or by
    /// Lightspeed before any provider call.
    Rejected,
    Cancelled,
}

/// Why entries left the active context.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextRemovalReason {
    /// A compaction the provider ran replaced them.
    ProviderCompacted,
    /// The request that first carried them was rejected, by the provider or by
    /// Lightspeed before any provider call, so they were never delivered and
    /// were withdrawn. These are entries of user input: a
    /// run's own input or a steering message, as each entry's `source` said when
    /// it was applied. The event's `joins` name the run and the rejected turn,
    /// and the run ends right after, normally as failed with `requestRejected`.
    /// The run record and the event history keep the input; later runs no
    /// longer send it.
    InputRejected,
}

/// What asked for a compaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextCompactionTrigger {
    /// `session/context/compact`.
    Manual,
    /// The context passed its compaction threshold.
    HighWatermark,
    /// The provider reported that the context no longer fits.
    ContextLimit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ContextCompactionStatus {
    Succeeded,
    Failed,
}

/// Why a run failed, as the harness classified it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RunFailureKindView {
    /// The harness or message stream was interrupted. A pending prompt can have an unknown outcome.
    AgentInterrupted,

    /// The context no longer fits the model, or holds too many entries to keep
    /// running, and compaction did not bring it down. `message` says what to do.
    ContextFailure,
    /// The provider or the path to it failed the generation, including a generation
    /// the provider cancelled unasked. A run someone cancelled has status `cancelled`
    /// and no failure.
    ModelFailure,
    /// The request was rejected as invalid or larger than the model accepts.
    /// `message` is the rejection word for word: the provider's own text, or
    /// Lightspeed's when it refused to send what the run brought, as when a
    /// text-only model is sent an image. The failure's `entryIds` name the
    /// context entries it is about, when that could be told. Resending the same
    /// context fails the same way.
    RequestRejected,
    /// The provider cut the response off at its output cap. Raising
    /// `maxOutputTokens` or lowering `reasoningEffort` can help; the partial text
    /// stays in context.
    OutputTruncated,
    /// The provider refused the request or filtered the response.
    ContentFiltered,
    /// The run needed another turn and its `maxTurns` allowed none. Its tool calls
    /// have results and the session stays usable.
    LimitExceeded,
    /// The harness refused a step of this run because of what the session holds.
    /// `message` is the refusal's own text. The session stays usable, and open
    /// tool calls were answered as cancelled.
    Internal,
    /// An external session's agent conversation can no longer be loaded, so
    /// the session cannot continue it. Runs already accepted fail this way;
    /// new runs are refused with the error kind `conversationLost`. The
    /// session stays readable and closable.
    ConversationLost,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RunAcceptedSourceView {
    /// A detached result, before the run has prepared its input.
    DetachedPromise {
        promise_id: String,
    },
    Input {
        entries: Vec<ContextEntryInputView>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallEventView {
    pub call_id: String,
    /// Admitted registry identity, absent when the model used an unavailable name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_id: Option<String>,
    pub tool_name: String,
    pub arguments_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolCallDisplayView>,
}

#[cfg(test)]
mod compaction_wire_tests {
    use super::CompactionPolicy;
    use serde_json::json;

    #[test]
    fn editor_compaction_fields_round_trip() {
        for (value, expected) in [
            (
                json!({"mode": "providerTriggered", "compactThresholdTokens": 250000}),
                CompactionPolicy::ProviderTriggered {
                    compact_threshold_tokens: Some(250000),
                },
            ),
            (
                json!({"mode": "providerStandalone", "compactThresholdTokens": 250000, "targetTokens": 100000}),
                CompactionPolicy::ProviderStandalone {
                    compact_threshold_tokens: Some(250000),
                    target_tokens: Some(100000),
                },
            ),
        ] {
            let decoded: CompactionPolicy = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(decoded, expected);
            assert_eq!(serde_json::to_value(decoded).unwrap(), value);
        }
    }
}

/// Display fields materialized with the session log.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, rename_all = "camelCase")]
pub struct SessionSummaryDetails {
    /// Environment-defined agent ID selected when an external session opened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_agent_id: Option<String>,
    /// Open vocabulary: awaiting while a run is parked on promises. Approval waiting remains in activity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_phase: Option<String>,
    /// When the current non-idle activity or phase began; absent while idle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_since_ms: Option<u64>,
    /// Most recent terminal run, independent of the current activity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run: Option<SessionLastRunView>,
    /// Last observed stopped workflow execution, cleared on recovery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_failure: Option<SessionExecutionFailureView>,
    /// Latest nonempty user or assistant message reduced to one plain line of at most 200 Unicode characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_preview: Option<String>,
    /// Role of the message represented by lastMessagePreview.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_role: Option<ContextMessageRoleView>,
    /// Observation time when the preview message entered the event log.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_at_ms: Option<u64>,
    /// Application-supplied display provenance of the preview message; not authenticated identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_origin: Option<String>,
    /// Environment selected by the session event log.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_environment_id: Option<EnvironmentId>,
    /// Attached catalog resource ids, grouped by kind.
    pub attachments: SessionAttachmentsView,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, rename_all = "camelCase")]
pub struct SessionAttachmentsView {
    pub workspaces: Vec<String>,
    pub environments: Vec<EnvironmentId>,
    pub mcp_servers: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionLastRunView {
    pub run_id: RunId,
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<RunFailureKindView>,
    pub finished_at_ms: u64,
}
