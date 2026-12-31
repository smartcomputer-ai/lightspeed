use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    CoreAgentState, DomainError, EnvironmentId, ModelSelection, ProviderApiKind, ToolChoice,
};

const MIN_OPENAI_RESPONSES_COMPACT_THRESHOLD: u32 = 1000;
const MIN_ANTHROPIC_MESSAGES_COMPACT_THRESHOLD: u32 = 50_000;

/// Configuration of a session: complete, with defaults filled in. The runtime makes it from the
/// session's profile or configuration. The harness never sees those, and records where a
/// configuration came from only as [`ConfigOrigin`].
///
/// Everything is off unless it is named: an absent section grants no tools and no access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RecordedSessionConfig")]
pub struct SessionConfig {
    pub model: ModelSelection,
    #[serde(default, skip_serializing_if = "ModelOptions::is_default")]
    pub options: ModelOptions,
    /// The machine that the session works on. Only together with `environment_use`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<SessionEnvironment>,
    /// How the agent may use a machine. It can be there without one, and then grants nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_use: Option<EnvironmentUse>,
    /// Workspaces that the session works in without a machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<WorkspacesConfig>,
    /// Servers of the universe's MCP catalog, by their unique ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<AgentsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub universe: Option<UniverseConfig>,
    /// Models that it can ask one question at a time, by their IDs.
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub models: Selection,
    #[serde(default, skip_serializing_if = "ToolsConfig::is_default")]
    pub tools: ToolsConfig,
}

/// A configuration as logs hold it. Earlier builds recorded the agents that a session can
/// start as `subagents`, and those of its machine in `environment_use`.
#[derive(Deserialize)]
struct RecordedSessionConfig {
    model: ModelSelection,
    #[serde(default)]
    options: ModelOptions,
    #[serde(default)]
    environment: Option<SessionEnvironment>,
    #[serde(default)]
    environment_use: Option<RecordedEnvironmentUse>,
    #[serde(default)]
    workspaces: Option<WorkspacesConfig>,
    #[serde(default)]
    mcp_servers: Vec<String>,
    #[serde(default)]
    agents: Option<AgentsConfig>,
    #[serde(default)]
    universe: Option<UniverseConfig>,
    #[serde(default)]
    models: Selection,
    #[serde(default)]
    subagents: Option<RecordedSubagents>,
    #[serde(default)]
    tools: ToolsConfig,
}

#[derive(Deserialize)]
struct RecordedEnvironmentUse {
    #[serde(flatten)]
    environment_use: EnvironmentUse,
    #[serde(default)]
    agents: bool,
}

#[derive(Default, Deserialize)]
struct RecordedSubagents {
    #[serde(default)]
    agents: Vec<String>,
    #[serde(flatten)]
    limits: SubagentLimits,
}

impl From<RecordedSessionConfig> for SessionConfig {
    fn from(recorded: RecordedSessionConfig) -> Self {
        let installed = recorded
            .environment_use
            .as_ref()
            .is_some_and(|environment_use| environment_use.agents);
        let earlier = (installed || recorded.subagents.is_some()).then(|| {
            let subagents = recorded.subagents.unwrap_or_default();
            AgentsConfig {
                profiles: Selection::Listed(subagents.agents),
                installed: match installed {
                    true => Selection::ALL,
                    false => Selection::default(),
                },
                limits: subagents.limits,
                ..Default::default()
            }
        });
        Self {
            model: recorded.model,
            options: recorded.options,
            environment: recorded.environment,
            environment_use: recorded
                .environment_use
                .map(|recorded| recorded.environment_use),
            workspaces: recorded.workspaces,
            mcp_servers: recorded.mcp_servers,
            agents: recorded.agents.or(earlier),
            universe: recorded.universe,
            models: recorded.models,
            tools: recorded.tools,
        }
    }
}

impl SessionConfig {
    /// A configuration in which everything but the model is off.
    pub fn new(model: ModelSelection) -> Self {
        Self {
            model,
            options: ModelOptions::default(),
            environment: None,
            environment_use: None,
            workspaces: None,
            mcp_servers: Vec::new(),
            agents: None,
            universe: None,
            models: Selection::default(),
            tools: ToolsConfig::default(),
        }
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        validate_options(&self.options, &self.model)?;
        validate_environment(self.environment.as_ref(), self.environment_use.as_ref())?;
        if let Some(workspaces) = &self.workspaces {
            if self.environment_use.is_some() {
                return Err(invalid(
                    "a session works on a machine or in attached workspaces, not both",
                ));
            }
            validate_workspace_attachments(&workspaces.attached)?;
        }
        validate_ids("MCP server", &self.mcp_servers)?;
        if let Some(agents) = &self.agents {
            validate_agents(agents)?;
        }
        if let Some(universe) = &self.universe {
            universe.environments.validate("environment")?;
            universe.mcp_servers.validate("MCP server")?;
            universe.workspaces.validate("workspace")?;
        }
        self.models.validate("model")?;
        if let Some(search) = &self.tools.web_search {
            validate_web_search(search, &self.model.api_kind)?;
        }
        if let Some(code_mode) = &self.tools.code_mode {
            code_mode.limits().validate()?;
        }
        Ok(())
    }

    /// The machine and how the agent may use it, if the session has one.
    pub fn machine(&self) -> Option<(&SessionEnvironment, &EnvironmentUse)> {
        self.environment.as_ref().zip(self.environment_use.as_ref())
    }

    /// The grant to start children. `None` if the session can't start any.
    pub fn delegation(&self) -> Option<&AgentsConfig> {
        self.agents.as_ref().filter(|agents| agents.can_start())
    }
}

/// What a configuration was made from. The runtime compares it with what the database wants
/// before a run, and the harness only records it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOrigin {
    /// Revision of the session's own row: its profile or configuration, and its environment.
    pub config_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_revision: Option<u64>,
}

/// A newer configuration that did not fit. The session goes on with the one it has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigRefusal {
    pub origin: ConfigOrigin,
    pub message: String,
}

pub(crate) fn validate_config_update_for_state(
    state: &CoreAgentState,
    config: &SessionConfig,
) -> Result<(), DomainError> {
    validate_recorded_config_update(state, config)?;
    config.validate()
}

/// The reducer's half of a config update. A recorded document already passed
/// the admission policy of its day, so replay keeps only the structure the rest
/// of the log depends on and never reapplies a newer policy.
pub(crate) fn validate_recorded_config_update(
    state: &CoreAgentState,
    config: &SessionConfig,
) -> Result<(), DomainError> {
    let current = current_config(state)?;
    validate_session_is_idle_for_config_update(state)?;
    validate_session_provider_is_pinned(&current.model, &config.model)
}

/// Options that apply to every request of the session. Per-run overrides ride [`RunConfig`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOptions {
    /// Reasoning effort tier as a provider-native string (e.g. "none", "high", "xhigh",
    /// "max"). The harness carries it opaquely; the LLM runtime validates it against the
    /// provider and materializes the request params. Never stored as provider JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Neutral processing class. Provider adapters lower it into their native vocabulary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processing_tier: Option<ModelProcessingTier>,
    /// Whether the model may call several tools in one turn. `None` leaves the provider
    /// default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_use: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionPolicy>,
    /// Not part of the public API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
}

impl ModelOptions {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ModelProcessingTier {
    Standard,
    Fast,
    Flex,
}

/// The machine and the directory that a session works in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEnvironment {
    pub environment_id: String,
    /// Relative to the root directory of the machine, or absolute. Absent means the root
    /// directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
}

impl SessionEnvironment {
    pub fn id(&self) -> EnvironmentId {
        EnvironmentId::new(self.environment_id.clone())
    }
}

/// How an agent may use its machine. Nothing here is about one certain machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentUse {
    pub access: EnvironmentAccess,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub instructions: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skills: bool,
    /// Offer the MCP servers that the machine advertises. Needs `exec`: a server runs code
    /// with the machine's variables.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mcp_servers: bool,
}

/// Ordered: each level implies the ones before it. `exec` grants processes, which can write
/// files regardless of the file tools, so read-only files with commands is not a meaningful
/// restriction and is not expressible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentAccess {
    Read,
    Edit,
    Exec,
}

impl EnvironmentAccess {
    pub fn allows_edit(self) -> bool {
        self >= Self::Edit
    }

    pub fn allows_exec(self) -> bool {
        self >= Self::Exec
    }

    /// The ladder as the model sees it, e.g. `read, edit, exec`.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "read, edit",
            Self::Exec => "read, edit, exec",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacesConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached: Vec<WorkspaceAttachment>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub instructions: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skills: bool,
}

impl WorkspacesConfig {
    /// The widest access of all attachments. `None` without any, which installs no file tools.
    pub fn tool_access(&self) -> Option<WorkspaceAccess> {
        self.attached
            .iter()
            .map(|attachment| attachment.access)
            .max()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceAttachment {
    pub path: String,
    pub workspace_id: String,
    pub access: WorkspaceAccess,
}

/// Access to an attached workspace. Ordered: `edit` implies `read`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceAccess {
    Read,
    Edit,
}

impl WorkspaceAccess {
    pub fn allows_edit(self) -> bool {
        self == Self::Edit
    }
}

/// Entries of one kind that an agent may use: all of them, or those that are listed. An
/// unknown ID is no error, because a list outlives what it names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Selection {
    All(SelectAll),
    Listed(Vec<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectAll {
    All,
}

impl Selection {
    pub const ALL: Self = Self::All(SelectAll::All);

    pub fn contains(&self, id: &str) -> bool {
        match self {
            Self::All(_) => true,
            Self::Listed(ids) => ids.iter().any(|listed| listed == id),
        }
    }

    /// Whether nothing is selected.
    pub fn is_none(&self) -> bool {
        matches!(self, Self::Listed(ids) if ids.is_empty())
    }

    /// The IDs, unless everything is selected.
    pub fn listed(&self) -> Option<&[String]> {
        match self {
            Self::All(_) => None,
            Self::Listed(ids) => Some(ids),
        }
    }

    fn validate(&self, what: &str) -> Result<(), DomainError> {
        validate_ids(what, self.listed().unwrap_or_default())
    }
}

impl Default for Selection {
    fn default() -> Self {
        Self::Listed(Vec::new())
    }
}

/// Which agents a session can start and reach, and the limits of its tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsConfig {
    /// Profiles that it can start.
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub profiles: Selection,
    /// Agents that are installed on machines, by their names.
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub installed: Selection,
    /// List, read and message sessions beyond its own tree. Those that are shared with the
    /// universe, never private ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<SelectAll>,
    /// Write configurations for its children.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub configure: bool,
    /// Change its own configuration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub configure_self: bool,
    #[serde(flatten)]
    pub limits: SubagentLimits,
}

impl AgentsConfig {
    pub fn can_start(&self) -> bool {
        self.configure || !self.profiles.is_none() || !self.installed.is_none()
    }
}

/// What a session can look up in its universe, and which machines it can choose.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UniverseConfig {
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub environments: Selection,
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub mcp_servers: Selection,
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub workspaces: Selection,
}

/// Identifies an advertised agent on its environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentExternalConfig {
    pub environment_id: String,
    pub agent_id: String,
}

/// Root-scoped sub-agent limits. Every descendant of a root session counts
/// against the root; a nested grant attenuates (element-wise minimum with
/// the limits pinned on its origin) and never widens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentLimits {
    /// A child at depth `d` may spawn only while `d + 1 <= max_depth`.
    #[serde(default = "default_subagent_max_depth")]
    pub max_depth: u32,
    /// Outstanding assignments across the entire delegation tree.
    #[serde(default = "default_subagent_max_concurrent")]
    pub max_concurrent: u32,
    /// Per-child run deadline. `None` means a child's run has no time limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_timeout_ms: Option<u64>,
}

pub const SUBAGENT_DEFAULT_MAX_DEPTH: u32 = 2;
pub const SUBAGENT_DEFAULT_MAX_CONCURRENT: u32 = 8;

impl Default for SubagentLimits {
    fn default() -> Self {
        Self {
            max_depth: SUBAGENT_DEFAULT_MAX_DEPTH,
            max_concurrent: SUBAGENT_DEFAULT_MAX_CONCURRENT,
            run_timeout_ms: None,
        }
    }
}

impl SubagentLimits {
    /// Element-wise minimum: the effective limits of a nested grant. An unset
    /// run timeout is no limit, so the other side's value stands.
    pub fn attenuated_by(self, outer: SubagentLimits) -> Self {
        Self {
            max_depth: self.max_depth.min(outer.max_depth),
            max_concurrent: self.max_concurrent.min(outer.max_concurrent),
            run_timeout_ms: match (self.run_timeout_ms, outer.run_timeout_ms) {
                (Some(inner), Some(outer)) => Some(inner.min(outer)),
                (inner, outer) => inner.or(outer),
            },
        }
    }
}

fn default_subagent_max_depth() -> u32 {
    SUBAGENT_DEFAULT_MAX_DEPTH
}

fn default_subagent_max_concurrent() -> u32 {
    SUBAGENT_DEFAULT_MAX_CONCURRENT
}

/// What Lightspeed itself brings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsConfig {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub web_fetch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search: Option<WebSearchConfig>,
    /// Timer promises through the sleep tool, plus await, cancel and detach.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timers: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_mode: Option<CodeModeConfig>,
}

impl ToolsConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchConfig {
    /// Empty means all domains.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_domains: Vec<String>,
}

/// JavaScript over the session's own callable tools. The other limits of the interpreter are
/// the same for everyone, see [`CodeModeLimits`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeModeConfig {
    pub timeout_ms: u64,
    pub max_tool_calls: u32,
}

impl Default for CodeModeConfig {
    fn default() -> Self {
        let limits = CodeModeLimits::default();
        Self {
            timeout_ms: limits.timeout_ms,
            max_tool_calls: limits.max_tool_calls,
        }
    }
}

impl CodeModeConfig {
    /// All limits of an execution.
    pub fn limits(&self) -> CodeModeLimits {
        let limits = CodeModeLimits::default();
        CodeModeLimits {
            timeout_ms: self.timeout_ms,
            max_tool_calls: self.max_tool_calls,
            max_outstanding_tool_calls: limits.max_outstanding_tool_calls.min(self.max_tool_calls),
            ..limits
        }
    }
}

pub const CODE_MODE_TIMEOUT_CEILING_MS: u64 = 600_000;

/// Per-execution budgets. Script options may narrow, but never widen them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CodeModeLimits {
    /// Total attempt time, including input loading, interpreter capacity waits,
    /// script evaluation, calls, and promise waits.
    pub timeout_ms: u64,
    pub max_memory_bytes: u64,
    pub max_stack_bytes: u64,
    pub max_source_bytes: u64,
    pub max_catalog_bytes: u64,
    pub max_request_bytes: u64,
    pub max_result_bytes: u64,
    pub max_output_bytes: u64,
    pub max_tool_calls: u32,
    pub max_outstanding_tool_calls: u32,
}

impl Default for CodeModeLimits {
    fn default() -> Self {
        Self {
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

impl CodeModeLimits {
    pub fn validate(&self) -> Result<(), DomainError> {
        for (name, value, ceiling) in [
            ("timeout_ms", self.timeout_ms, CODE_MODE_TIMEOUT_CEILING_MS),
            ("max_memory_bytes", self.max_memory_bytes, 512 * 1024 * 1024),
            ("max_stack_bytes", self.max_stack_bytes, 8 * 1024 * 1024),
            ("max_source_bytes", self.max_source_bytes, 1024 * 1024),
            ("max_catalog_bytes", self.max_catalog_bytes, 8 * 1024 * 1024),
            ("max_request_bytes", self.max_request_bytes, 8 * 1024 * 1024),
            ("max_result_bytes", self.max_result_bytes, 8 * 1024 * 1024),
            ("max_output_bytes", self.max_output_bytes, 8 * 1024 * 1024),
            ("max_tool_calls", u64::from(self.max_tool_calls), 1024),
            (
                "max_outstanding_tool_calls",
                u64::from(self.max_outstanding_tool_calls),
                64,
            ),
        ] {
            if value == 0 || value > ceiling {
                return Err(DomainError::InvariantViolation(format!(
                    "code mode {name} must be between 1 and {ceiling}"
                )));
            }
        }
        if self.max_outstanding_tool_calls > self.max_tool_calls {
            return Err(DomainError::InvariantViolation(
                "code mode outstanding calls cannot exceed total calls".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "mode")]
pub enum CompactionPolicy {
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

// ---------------------------------------------------------------------------
// Per-run overrides
// ---------------------------------------------------------------------------

/// Per-run overrides carried on run requests. Not part of [`SessionConfig`]:
/// session-level defaults live in [`ModelOptions`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunConfig {
    /// Original target of a steer admitted as a new run after that target
    /// finished. Part of submission identity, never a provider setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_target: Option<crate::RunId>,
    /// Model turns this run may start. Unset means unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processing_tier: Option<ModelProcessingTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_use: Option<bool>,
}

impl RunConfig {
    pub fn validate_provider_compatibility(
        &self,
        session_model: &ModelSelection,
    ) -> Result<(), DomainError> {
        if let Some(model) = self.model_override.as_ref() {
            validate_session_provider_is_pinned(session_model, model)?;
        }
        let api_kind = &session_model.api_kind;
        if self.processing_tier.is_some()
            && !matches!(
                api_kind,
                ProviderApiKind::OpenAiResponses | ProviderApiKind::OpenAiCompletions
            )
        {
            return Err(DomainError::ProviderCompatibility(
                "processing tier requires an OpenAI API kind".to_owned(),
            ));
        }
        if self.processing_tier.is_some()
            && self
                .model_override
                .as_ref()
                .is_some_and(|model| model.provider_id != "openai")
        {
            return Err(DomainError::ProviderCompatibility(
                "processing tier is supported only by the built-in openai provider".to_owned(),
            ));
        }
        Ok(())
    }
}

pub(crate) fn validate_run_config_for_state(
    state: &CoreAgentState,
    run_config: &RunConfig,
) -> Result<(), DomainError> {
    validate_max_turns(run_config.max_turns)?;
    let config = current_config(state)?;
    run_config.validate_provider_compatibility(&config.model)?;
    let model = run_config.model_override.as_ref().unwrap_or(&config.model);
    // Only what this request itself names is the caller's to correct. A session's
    // own choice can dangle because a tool went away, and a run nobody is waiting on
    // would be lost if refused here: that run starts and fails with this message.
    validate_tool_choice_for_tools(&state.tooling.tools, run_config.tool_choice.as_ref())?;
    crate::validate_tools_for_api_kind(state.tooling.tools.values(), &model.api_kind)
}

/// The reducer's half of a run request. A committed run has already passed
/// admission, so replay preserves its configuration and only keeps the session
/// on the provider its retained context belongs to.
pub(crate) fn validate_recorded_run_config(
    state: &CoreAgentState,
    run_config: &RunConfig,
) -> Result<(), DomainError> {
    let config = current_config(state)?;
    match run_config.model_override.as_ref() {
        Some(model) => validate_session_provider_is_pinned(&config.model, model),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

fn validate_max_turns(max_turns: Option<u32>) -> Result<(), DomainError> {
    if max_turns == Some(0) {
        return Err(DomainError::InvariantViolation(
            "maxTurns must be at least 1; leave it unset for no limit".to_owned(),
        ));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> DomainError {
    DomainError::InvariantViolation(message.into())
}

fn validate_options(options: &ModelOptions, model: &ModelSelection) -> Result<(), DomainError> {
    if options
        .reasoning_effort
        .as_ref()
        .is_some_and(|effort| effort.trim().is_empty())
    {
        return Err(invalid(
            "reasoning_effort must be a non-empty string when set",
        ));
    }
    if options.processing_tier.is_some()
        && (model.provider_id != "openai"
            || !matches!(
                model.api_kind,
                ProviderApiKind::OpenAiResponses | ProviderApiKind::OpenAiCompletions
            ))
    {
        return Err(DomainError::ProviderCompatibility(
            "processing tier is supported only by the built-in openai provider".to_owned(),
        ));
    }
    if options.input_limit_tokens == Some(0) {
        return Err(DomainError::ProviderCompatibility(
            "input_limit_tokens must be positive".into(),
        ));
    }
    match &options.compaction {
        None => Ok(()),
        Some(policy) => validate_compaction_for_api_kind(policy, &model.api_kind),
    }
}

fn validate_environment(
    environment: Option<&SessionEnvironment>,
    environment_use: Option<&EnvironmentUse>,
) -> Result<(), DomainError> {
    if let Some(environment) = environment {
        if environment_use.is_none() {
            return Err(invalid(
                "a session can only have an environment together with environment_use",
            ));
        }
        EnvironmentId::try_new(environment.environment_id.clone())
            .map_err(|error| invalid(format!("invalid environment: {error}")))?;
        if environment
            .directory
            .as_ref()
            .is_some_and(|directory| directory.trim().is_empty() || directory.contains('\0'))
        {
            return Err(invalid(
                "the directory of an environment must be a nonempty path when set",
            ));
        }
    }
    if let Some(environment_use) = environment_use
        && environment_use.mcp_servers
        && !environment_use.access.allows_exec()
    {
        return Err(invalid(
            "the MCP servers of an environment need exec access",
        ));
    }
    Ok(())
}

fn validate_ids(what: &str, ids: &[String]) -> Result<(), DomainError> {
    let mut seen = BTreeSet::new();
    for id in ids {
        if id.trim().is_empty() {
            return Err(invalid(format!("{what} id must be non-empty")));
        }
        if !seen.insert(id) {
            return Err(invalid(format!("{what} {id} is listed more than once")));
        }
    }
    Ok(())
}

fn validate_agents(agents: &AgentsConfig) -> Result<(), DomainError> {
    agents.profiles.validate("agent profile")?;
    agents.installed.validate("installed agent")?;
    let limits = &agents.limits;
    if limits.max_depth == 0 || limits.max_concurrent == 0 {
        return Err(invalid(
            "agents limits maxDepth and maxConcurrent must be at least 1",
        ));
    }
    if limits.run_timeout_ms == Some(0) {
        return Err(invalid("agents runTimeoutMs must be at least 1 when set"));
    }
    Ok(())
}

fn validate_workspace_attachments(attachments: &[WorkspaceAttachment]) -> Result<(), DomainError> {
    let mut paths: Vec<&str> = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let path = attachment.path.as_str();
        validate_workspace_path(path)?;
        if paths.iter().any(|existing| {
            *existing == path
                || existing.starts_with(&format!("{path}/"))
                || path.starts_with(&format!("{existing}/"))
        }) {
            return Err(DomainError::InvariantViolation(format!(
                "workspace attachment path {path:?} overlaps another workspace attachment"
            )));
        }
        if attachment.workspace_id.trim().is_empty() {
            return Err(invalid(
                "workspace attachment workspace_id must not be empty",
            ));
        }
        paths.push(path);
    }
    Ok(())
}

fn validate_workspace_path(path: &str) -> Result<(), DomainError> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(DomainError::InvariantViolation(format!(
            "workspace attachment path {path:?} must be absolute"
        )));
    }
    if path.len() > 1 && path.ends_with('/') {
        return Err(DomainError::InvariantViolation(format!(
            "workspace attachment path {path:?} must be canonical"
        )));
    }
    if path
        .split('/')
        .skip(1)
        .any(|part| part.is_empty() || part == "." || part == ".." || part.contains('\0'))
    {
        return Err(DomainError::InvariantViolation(format!(
            "workspace attachment path {path:?} must be canonical"
        )));
    }
    Ok(())
}

fn validate_web_search(
    search: &WebSearchConfig,
    api_kind: &ProviderApiKind,
) -> Result<(), DomainError> {
    if !matches!(
        api_kind,
        ProviderApiKind::OpenAiResponses | ProviderApiKind::AnthropicMessages
    ) {
        return Err(DomainError::ProviderCompatibility(format!(
            "web search requires OpenAI Responses or Anthropic Messages api kind, got {api_kind:?}"
        )));
    }
    if search
        .allowed_domains
        .iter()
        .chain(&search.blocked_domains)
        .any(|domain| domain.trim().is_empty())
    {
        return Err(invalid("web search domains must not contain empty entries"));
    }
    if api_kind == &ProviderApiKind::AnthropicMessages
        && !search.allowed_domains.is_empty()
        && !search.blocked_domains.is_empty()
    {
        return Err(DomainError::ProviderCompatibility(
            "Anthropic web search accepts allowedDomains or blockedDomains, not both".to_owned(),
        ));
    }
    Ok(())
}

/// A specific tool choice has to name one of these tools. Hosts check this while
/// preparing a toolset, so the caller hears it before a run depends on it.
pub fn validate_tool_choice_for_tools(
    tools: &std::collections::BTreeMap<crate::ToolId, crate::ToolSpec>,
    tool_choice: Option<&ToolChoice>,
) -> Result<(), DomainError> {
    let Some(ToolChoice::Specific { tool_id }) = tool_choice else {
        return Ok(());
    };
    if tools.contains_key(tool_id) {
        Ok(())
    } else {
        Err(DomainError::InvariantViolation(format!(
            "tool_choice references missing active tool {}",
            tool_id
        )))
    }
}

/// Whether requests of this API kind can carry `policy`. Sessions check their own
/// policy with it, and run preparation checks a model's default compaction before
/// recording it for a run.
pub fn validate_compaction_for_api_kind(
    policy: &CompactionPolicy,
    api_kind: &ProviderApiKind,
) -> Result<(), DomainError> {
    match (policy, api_kind) {
        (CompactionPolicy::Disabled, _) => Ok(()),
        (
            CompactionPolicy::ProviderTriggered {
                compact_threshold_tokens,
            },
            ProviderApiKind::OpenAiResponses,
        ) => validate_openai_responses_compact_threshold(*compact_threshold_tokens),
        (
            CompactionPolicy::ProviderTriggered {
                compact_threshold_tokens,
            },
            ProviderApiKind::AnthropicMessages,
        ) => {
            if compact_threshold_tokens
                .is_some_and(|threshold| threshold < MIN_ANTHROPIC_MESSAGES_COMPACT_THRESHOLD)
            {
                return Err(DomainError::ProviderCompatibility(format!(
                    "Anthropic Messages compact_threshold_tokens must be at least {} when set",
                    MIN_ANTHROPIC_MESSAGES_COMPACT_THRESHOLD
                )));
            }
            Ok(())
        }
        (
            CompactionPolicy::ProviderStandalone {
                compact_threshold_tokens,
                target_tokens,
            },
            ProviderApiKind::OpenAiResponses
            | ProviderApiKind::OpenAiCompletions
            | ProviderApiKind::AnthropicMessages,
        ) => validate_provider_standalone_compaction(*compact_threshold_tokens, *target_tokens),
        (CompactionPolicy::ProviderTriggered { .. }, api_kind) => {
            Err(DomainError::ProviderCompatibility(format!(
                "provider-triggered compaction requires OpenAI Responses or Anthropic Messages api kind, got {:?}",
                api_kind
            )))
        }
    }
}

fn validate_openai_responses_compact_threshold(
    compact_threshold_tokens: Option<u32>,
) -> Result<(), DomainError> {
    if compact_threshold_tokens
        .is_some_and(|threshold| threshold < MIN_OPENAI_RESPONSES_COMPACT_THRESHOLD)
    {
        return Err(DomainError::ProviderCompatibility(format!(
            "OpenAI Responses compact_threshold_tokens must be at least {} when set",
            MIN_OPENAI_RESPONSES_COMPACT_THRESHOLD
        )));
    }
    Ok(())
}

fn validate_provider_standalone_compaction(
    compact_threshold_tokens: Option<u32>,
    target_tokens: Option<u32>,
) -> Result<(), DomainError> {
    if compact_threshold_tokens.is_some_and(|tokens| tokens == 0) {
        return Err(DomainError::ProviderCompatibility(
            "provider-standalone compaction compact_threshold_tokens must be greater than 0 when set"
                .to_owned(),
        ));
    }
    if target_tokens.is_some_and(|tokens| tokens == 0) {
        return Err(DomainError::ProviderCompatibility(
            "provider-standalone compaction target_tokens must be greater than 0 when set"
                .to_owned(),
        ));
    }
    Ok(())
}

fn current_config(state: &CoreAgentState) -> Result<&SessionConfig, DomainError> {
    state
        .lifecycle
        .config
        .as_ref()
        .ok_or_else(|| DomainError::InvariantViolation("open session is missing config".to_owned()))
}

fn validate_session_is_idle_for_config_update(state: &CoreAgentState) -> Result<(), DomainError> {
    if state.runs.between_runs() {
        Ok(())
    } else {
        Err(DomainError::InvariantViolation(
            "session config can only change while no run is active or queued".to_owned(),
        ))
    }
}

/// Model changes retain the configured provider and API kind. Sharing a wire
/// protocol does not make opaque context portable between providers.
fn validate_session_provider_is_pinned(
    pinned: &ModelSelection,
    proposed: &ModelSelection,
) -> Result<(), DomainError> {
    if proposed.provider_id != pinned.provider_id {
        return Err(DomainError::ProviderCompatibility(format!(
            "session provider is pinned to {}, got {}; create a new session for another provider",
            pinned.provider_id, proposed.provider_id
        )));
    }
    if proposed.api_kind != pinned.api_kind {
        return Err(DomainError::ProviderCompatibility(format!(
            "session provider api kind is pinned to {:?}, got {:?}",
            pinned.api_kind, proposed.api_kind
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(api_kind: ProviderApiKind, compaction: Option<CompactionPolicy>) -> SessionConfig {
        SessionConfig {
            options: ModelOptions {
                compaction,
                ..Default::default()
            },
            ..SessionConfig::new(ModelSelection {
                api_kind,
                provider_id: "provider".to_owned(),
                model: "model".to_owned(),
            })
        }
    }

    #[test]
    fn native_state_does_not_pin_the_model_within_a_route() {
        use crate::{
            AcceptedRunEvent, BlobRef, ContentRef, ContextEntry, ContextEntryId, ContextEntryInput,
            ContextEntryKind, ContextEntrySource, ContextEvent, ContextMessageRole,
            CoreAgentCommand, CoreAgentEntry, CoreAgentEvent, CoreAgentLifecycleEvent, EventSeq,
            RunEvent, RunId, RunRequestCommand, RunRequestSource, RunSource, SessionPosition,
            admit_command, apply_event,
        };
        for (api_kind, kind, provider_kind) in [
            (
                ProviderApiKind::OpenAiResponses,
                ContextEntryKind::ReasoningState,
                None,
            ),
            (
                ProviderApiKind::OpenAiResponses,
                ContextEntryKind::ProviderOpaque,
                Some(crate::OPENAI_RESPONSES_COMPACTION_PROVIDER_KIND),
            ),
            (
                ProviderApiKind::AnthropicMessages,
                ContextEntryKind::ProviderOpaque,
                Some(crate::ANTHROPIC_MESSAGES_COMPACTION_PROVIDER_KIND),
            ),
        ] {
            let original = config(api_kind, None);
            let changed = SessionConfig {
                model: ModelSelection {
                    model: "another-model".into(),
                    ..original.model.clone()
                },
                ..original.clone()
            };
            let native = ContextEntry {
                entry_id: ContextEntryId::new(1),
                key: None,
                kind,
                source: ContextEntrySource::ContextEdit,
                content: ContentRef {
                    content_ref: BlobRef::from_bytes(b"native state"),
                    media_type: None,
                    provider_kind: provider_kind.map(str::to_owned),
                },
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
                supersedes: None,
            };
            let events = [
                CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::Opened {
                    origin: Default::default(),
                    config: original,
                }),
                CoreAgentEvent::Context(ContextEvent::entries_applied(0, vec![native])),
            ];
            let entry = |seq, event| CoreAgentEntry {
                position: SessionPosition {
                    seq: EventSeq::new(seq),
                },
                observed_at_ms: seq,
                joins: Default::default(),
                event,
            };
            let history = vec![entry(1, events[0].clone()), entry(2, events[1].clone())];
            let mut state = CoreAgentState::new();
            for event in &history {
                apply_event(&mut state, event).unwrap();
            }
            let run_config = RunConfig {
                model_override: Some(changed.model.clone()),
                ..Default::default()
            };
            let input = vec![ContextEntryInput {
                kind: ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                content: ContentRef {
                    content_ref: BlobRef::from_bytes(b"continue"),
                    media_type: Some("text/plain".into()),
                    provider_kind: None,
                },
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }];
            for command in [
                CoreAgentCommand::ReplaceSessionConfig {
                    origin: Default::default(),
                    expected_revision: None,
                    config: changed.clone(),
                },
                CoreAgentCommand::RequestRun(RunRequestCommand {
                    submission_id: None,
                    source: RunRequestSource::Input {
                        input: input.clone(),
                    },
                    run_config: run_config.clone(),
                    model_facts: Default::default(),
                    prepare_at_start: false,
                    notify_on_terminal: vec![],
                    requested_by: None,
                }),
            ] {
                let proposals = admit_command(&state, command, 3)
                    .expect("native state goes to the new model, which keeps or drops it");
                assert_eq!(proposals.len(), 1);
            }
            for recorded in [
                CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::ConfigChanged {
                    origin: Default::default(),
                    config: changed.clone(),
                    revision: 1,
                }),
                CoreAgentEvent::Run(RunEvent::Accepted(AcceptedRunEvent {
                    run_id: RunId::new(1),
                    submission_id: None,
                    source: RunSource::Input { input },
                    run_config,
                    model_facts: Default::default(),
                    prepare_at_start: false,
                    config_revision: 0,
                    notify_on_terminal: vec![],
                    requested_by: None,
                })),
            ] {
                let mut committed = history.clone();
                committed.push(entry(3, recorded));
                let serialized = serde_json::to_vec(&committed).unwrap();
                let decoded: Vec<CoreAgentEntry> = serde_json::from_slice(&serialized).unwrap();
                let mut replay = CoreAgentState::new();
                for event in &decoded {
                    apply_event(&mut replay, event).expect("recorded model change replays");
                }
                let mut applied = state.clone();
                apply_event(&mut applied, committed.last().unwrap()).unwrap();
                assert_eq!(replay, applied);
                if let Some(run) = replay.runs.queued.first() {
                    assert_eq!(run.run_config.model_override.as_ref(), Some(&changed.model));
                } else {
                    assert_eq!(
                        replay.lifecycle.config.as_ref().unwrap().model,
                        changed.model
                    );
                }
            }
        }
    }

    #[test]
    fn session_route_is_pinned_at_admission_and_replay_while_models_can_change() {
        use crate::{
            CommandError, CommandRejectionKind, CoreAgentCommand, CoreAgentEntry, CoreAgentEvent,
            CoreAgentLifecycleEvent, EventSeq, SessionPosition, admit_command, apply_event,
        };
        let mut original = config(ProviderApiKind::OpenAiCompletions, None);
        original.model.provider_id = "openrouter".into();
        original.model.model = "deepseek/model".into();
        let mut state = CoreAgentState::new();
        let mut history = Vec::new();
        for command in [
            CoreAgentCommand::OpenSession {
                origin: Default::default(),
                config: original.clone(),
            },
            CoreAgentCommand::ReplaceSessionConfig {
                origin: Default::default(),
                expected_revision: None,
                config: {
                    let mut changed = original.clone();
                    changed.model.model = "glm/model".into();
                    changed
                },
            },
            CoreAgentCommand::ReplaceSessionConfig {
                origin: Default::default(),
                expected_revision: None,
                config: original.clone(),
            },
        ] {
            for proposal in admit_command(&state, command, 1).expect("compatible model change") {
                let entry = CoreAgentEntry {
                    position: SessionPosition {
                        seq: EventSeq::new(history.len() as u64 + 1),
                    },
                    observed_at_ms: 1,
                    joins: proposal.joins,
                    event: proposal.event,
                };
                apply_event(&mut state, &entry).unwrap();
                history.push(entry);
            }
        }
        let mut replay = CoreAgentState::new();
        for entry in &history {
            apply_event(&mut replay, entry).unwrap();
        }
        assert_eq!(state, replay);
        assert_eq!(
            state.lifecycle.config.as_ref().unwrap().model,
            original.model
        );
        // These checks also apply to a newly opened session with no context or runs.
        for pinned_state in [&state, &{
            let mut empty = CoreAgentState::new();
            apply_event(&mut empty, &history[0]).unwrap();
            empty
        }] {
            for changed in [
                ModelSelection {
                    provider_id: "glm".into(),
                    ..original.model.clone()
                },
                ModelSelection {
                    api_kind: ProviderApiKind::OpenAiResponses,
                    ..original.model.clone()
                },
            ] {
                let proposed = SessionConfig {
                    model: changed.clone(),
                    ..original.clone()
                };
                assert!(
                    matches!(admit_command(pinned_state, CoreAgentCommand::ReplaceSessionConfig { origin: Default::default(),
                    expected_revision: None, config: proposed.clone()
                }, 2), Err(CommandError::Rejected(rejection)) if rejection.kind == CommandRejectionKind::ProviderCompatibility)
                );
                assert!(matches!(
                    validate_run_config_for_state(
                        pinned_state,
                        &RunConfig {
                            model_override: Some(changed),
                            ..Default::default()
                        }
                    ),
                    Err(DomainError::ProviderCompatibility(_))
                ));
                let mut invalid_replay = pinned_state.clone();
                let entry = CoreAgentEntry {
                    position: SessionPosition {
                        seq: EventSeq::new(
                            pinned_state.reduced_to.as_ref().unwrap().seq.as_u64() + 1,
                        ),
                    },
                    observed_at_ms: 2,
                    joins: Default::default(),
                    event: CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::ConfigChanged {
                        origin: Default::default(),
                        config: proposed,
                        revision: pinned_state.lifecycle.config_revision + 1,
                    }),
                };
                assert!(matches!(
                    apply_event(&mut invalid_replay, &entry),
                    Err(DomainError::ProviderCompatibility(_))
                ));
            }
            for model in ["deepseek/model", "glm/model"] {
                validate_run_config_for_state(
                    pinned_state,
                    &RunConfig {
                        model_override: Some(ModelSelection {
                            model: model.into(),
                            ..original.model.clone()
                        }),
                        ..Default::default()
                    },
                )
                .expect("same aggregator allows model changes");
            }
        }
    }

    #[test]
    fn provider_triggered_compaction_rejects_too_small_openai_threshold() {
        let config = config(
            ProviderApiKind::OpenAiResponses,
            Some(CompactionPolicy::ProviderTriggered {
                compact_threshold_tokens: Some(999),
            }),
        );

        let error = config
            .validate()
            .expect_err("threshold below provider minimum must fail");

        assert!(matches!(error, DomainError::ProviderCompatibility(_)));
    }

    #[test]
    fn provider_triggered_compaction_accepts_optional_or_minimum_openai_threshold() {
        for compact_threshold_tokens in [None, Some(MIN_OPENAI_RESPONSES_COMPACT_THRESHOLD)] {
            let config = config(
                ProviderApiKind::OpenAiResponses,
                Some(CompactionPolicy::ProviderTriggered {
                    compact_threshold_tokens,
                }),
            );

            config
                .validate()
                .expect("valid OpenAI provider-triggered compaction");
        }
    }

    #[test]
    fn provider_triggered_compaction_rejects_openai_completions_api_kind() {
        let config = config(
            ProviderApiKind::OpenAiCompletions,
            Some(CompactionPolicy::ProviderTriggered {
                compact_threshold_tokens: None,
            }),
        );

        let error = config
            .validate()
            .expect_err("Chat Completions has no provider-triggered compaction");

        assert!(matches!(error, DomainError::ProviderCompatibility(_)));
    }

    #[test]
    fn provider_triggered_compaction_validates_anthropic_threshold() {
        for threshold in [None, Some(50_000), Some(150_000)] {
            config(
                ProviderApiKind::AnthropicMessages,
                Some(CompactionPolicy::ProviderTriggered {
                    compact_threshold_tokens: threshold,
                }),
            )
            .validate()
            .expect("valid Anthropic compaction threshold");
        }
        for threshold in [0, 1000, 49_999] {
            let error = config(
                ProviderApiKind::AnthropicMessages,
                Some(CompactionPolicy::ProviderTriggered {
                    compact_threshold_tokens: Some(threshold),
                }),
            )
            .validate()
            .expect_err("threshold below Anthropic minimum");
            assert!(matches!(error, DomainError::ProviderCompatibility(_)));
        }
    }

    #[test]
    fn provider_standalone_compaction_rejects_zero_values() {
        for compaction in [
            CompactionPolicy::ProviderStandalone {
                compact_threshold_tokens: Some(0),
                target_tokens: Some(128),
            },
            CompactionPolicy::ProviderStandalone {
                compact_threshold_tokens: Some(128),
                target_tokens: Some(0),
            },
        ] {
            let config = config(ProviderApiKind::OpenAiResponses, Some(compaction));

            let error = config
                .validate()
                .expect_err("zero standalone compaction values must fail");

            assert!(matches!(error, DomainError::ProviderCompatibility(_)));
        }
    }

    #[test]
    fn provider_standalone_compaction_accepts_anthropic_messages_api_kind() {
        let config = config(
            ProviderApiKind::AnthropicMessages,
            Some(CompactionPolicy::ProviderStandalone {
                compact_threshold_tokens: None,
                target_tokens: None,
            }),
        );

        config
            .validate()
            .expect("provider-standalone compaction supports Anthropic Messages");
    }

    #[test]
    fn provider_standalone_compaction_accepts_openai_completions_api_kind() {
        let config = config(
            ProviderApiKind::OpenAiCompletions,
            Some(CompactionPolicy::ProviderStandalone {
                compact_threshold_tokens: None,
                target_tokens: None,
            }),
        );

        config
            .validate()
            .expect("provider-standalone compaction supports OpenAI Completions");
    }

    fn on_machine(access: EnvironmentAccess) -> SessionConfig {
        SessionConfig {
            environment: Some(SessionEnvironment {
                environment_id: "env-a".to_owned(),
                directory: Some("shop".to_owned()),
            }),
            environment_use: Some(EnvironmentUse {
                access,
                instructions: true,
                skills: true,
                mcp_servers: false,
            }),
            ..config(ProviderApiKind::OpenAiResponses, None)
        }
    }

    fn workspace(path: &str, access: WorkspaceAccess) -> WorkspaceAttachment {
        WorkspaceAttachment {
            path: path.to_owned(),
            workspace_id: "notes".to_owned(),
            access,
        }
    }

    fn assert_invalid(config: &SessionConfig) {
        assert!(
            matches!(config.validate(), Err(DomainError::InvariantViolation(_))),
            "{config:?}"
        );
    }

    #[test]
    fn a_machine_needs_its_use_and_a_sound_directory() {
        let valid = on_machine(EnvironmentAccess::Read);
        for directory in [None, Some("shop/api"), Some("/srv/shop"), Some("C:/shop")] {
            let mut config = valid.clone();
            config.environment.as_mut().unwrap().directory = directory.map(str::to_owned);
            config.validate().expect("relative and absolute both count");
        }
        for directory in ["", "  ", "a\0b"] {
            let mut config = valid.clone();
            config.environment.as_mut().unwrap().directory = Some(directory.to_owned());
            assert_invalid(&config);
        }
        let mut config = valid.clone();
        config.environment.as_mut().unwrap().environment_id = String::new();
        assert_invalid(&config);

        // The use can be there without a machine, but not the other way round.
        let mut config = valid.clone();
        config.environment = None;
        config.validate().unwrap();
        assert_eq!(config.machine(), None);
        let mut config = valid;
        config.environment_use = None;
        assert_invalid(&config);
    }

    #[test]
    fn a_session_works_on_a_machine_or_in_workspaces() {
        let mut config = on_machine(EnvironmentAccess::Exec);
        config.environment = None;
        config.workspaces = Some(WorkspacesConfig::default());
        assert_invalid(&config);
        config.environment_use = None;
        config.validate().unwrap();
    }

    #[test]
    fn servers_of_a_machine_need_exec() {
        for access in [
            EnvironmentAccess::Read,
            EnvironmentAccess::Edit,
            EnvironmentAccess::Exec,
        ] {
            let mut config = on_machine(access);
            config.environment_use.as_mut().unwrap().mcp_servers = true;
            assert_eq!(config.validate().is_ok(), access.allows_exec());
        }
    }

    #[test]
    fn starting_children_needs_something_to_start() {
        let mut config = config(ProviderApiKind::OpenAiResponses, None);
        assert_eq!(config.delegation(), None);
        config.agents = Some(AgentsConfig {
            reach: Some(SelectAll::All),
            configure_self: true,
            ..Default::default()
        });
        config.validate().expect("reading others needs no children");
        assert_eq!(config.delegation(), None);
        for agents in [
            AgentsConfig {
                profiles: Selection::ALL,
                ..Default::default()
            },
            AgentsConfig {
                installed: Selection::Listed(vec!["codex".to_owned()]),
                ..Default::default()
            },
            AgentsConfig {
                configure: true,
                ..Default::default()
            },
        ] {
            config.agents = Some(agents.clone());
            assert_eq!(config.delegation(), Some(&agents));
        }
    }

    #[test]
    fn what_earlier_builds_recorded_keeps_its_grants() {
        let recorded = |environment_use, subagents| {
            let mut value =
                serde_json::to_value(config(ProviderApiKind::OpenAiResponses, None)).unwrap();
            for (key, section) in [
                ("environment_use", environment_use),
                ("subagents", subagents),
            ] {
                value[key] = section;
            }
            serde_json::from_value::<SessionConfig>(value).unwrap()
        };
        let machine = |agents| serde_json::json!({ "access": "exec", "agents": agents });
        let subagents = serde_json::json!({ "agents": ["reviewer"], "max_depth": 1 });
        let limits = SubagentLimits {
            max_depth: 1,
            ..Default::default()
        };

        let both = recorded(machine(true), subagents.clone());
        assert!(both.environment_use.unwrap().access.allows_exec());
        assert_eq!(
            both.agents,
            Some(AgentsConfig {
                profiles: Selection::Listed(vec!["reviewer".to_owned()]),
                installed: Selection::ALL,
                limits,
                ..Default::default()
            })
        );
        let profiles = recorded(machine(false), subagents).agents.unwrap();
        assert!(profiles.installed.is_none());
        let installed = recorded(machine(true), serde_json::Value::Null)
            .agents
            .unwrap();
        assert!(installed.profiles.is_none());
        assert_eq!(installed.limits, SubagentLimits::default());
        assert_eq!(
            recorded(machine(false), serde_json::Value::Null).agents,
            None
        );
    }

    #[test]
    fn a_selection_is_all_or_a_list() {
        for (json, selection) in [
            (serde_json::json!("all"), Selection::ALL),
            (
                serde_json::json!(["reviewer"]),
                Selection::Listed(vec!["reviewer".to_owned()]),
            ),
        ] {
            assert_eq!(serde_json::to_value(&selection).unwrap(), json);
            assert_eq!(
                serde_json::from_value::<Selection>(json).unwrap(),
                selection
            );
        }
        assert!(serde_json::from_value::<Selection>(serde_json::json!("some")).is_err());
        assert!(Selection::ALL.contains("anything") && !Selection::ALL.is_none());
        assert!(Selection::default().is_none() && !Selection::default().contains("reviewer"));
    }

    #[test]
    fn listed_ids_are_unique_and_not_empty() {
        for (ids, valid) in [
            (vec![], true),
            (vec!["github", "wiki"], true),
            (vec!["github", "github"], false),
            (vec![" "], false),
        ] {
            let ids: Vec<String> = ids.into_iter().map(str::to_owned).collect();
            let mut config = config(ProviderApiKind::OpenAiResponses, None);
            config.mcp_servers = ids.clone();
            assert_eq!(config.validate().is_ok(), valid, "{ids:?}");
            config.mcp_servers.clear();
            config.agents = Some(AgentsConfig {
                profiles: Selection::Listed(ids.clone()),
                ..Default::default()
            });
            assert_eq!(config.validate().is_ok(), valid, "{ids:?}");
        }
    }

    #[test]
    fn workspace_paths_are_canonical_and_do_not_overlap() {
        for (paths, valid) in [
            (vec!["/notes", "/docs"], true),
            (vec!["/notes", "/notes-old"], true),
            (vec!["/"], false),
            (vec!["/notes", "/notes"], false),
            (vec!["/notes", "/notes/old"], false),
            (vec!["notes"], false),
            (vec!["/notes/"], false),
            (vec!["/notes/../docs"], false),
            (vec![""], false),
        ] {
            let mut config = config(ProviderApiKind::OpenAiResponses, None);
            config.workspaces = Some(WorkspacesConfig {
                attached: paths
                    .iter()
                    .map(|path| workspace(path, WorkspaceAccess::Read))
                    .collect(),
                ..Default::default()
            });
            assert_eq!(config.validate().is_ok(), valid, "{paths:?}");
        }
        let mut config = config(ProviderApiKind::OpenAiResponses, None);
        let mut unnamed = workspace("/notes", WorkspaceAccess::Read);
        unnamed.workspace_id = String::new();
        config.workspaces = Some(WorkspacesConfig {
            attached: vec![unnamed],
            ..Default::default()
        });
        assert_invalid(&config);
    }

    #[test]
    fn workspace_tools_follow_the_widest_access() {
        let mut workspaces = WorkspacesConfig::default();
        assert_eq!(workspaces.tool_access(), None);
        workspaces
            .attached
            .push(workspace("/docs", WorkspaceAccess::Read));
        assert_eq!(workspaces.tool_access(), Some(WorkspaceAccess::Read));
        workspaces
            .attached
            .push(workspace("/notes", WorkspaceAccess::Edit));
        assert_eq!(workspaces.tool_access(), Some(WorkspaceAccess::Edit));
    }

    #[test]
    fn web_search_depends_on_the_api_kind() {
        let search = |api_kind, allowed: &[&str], blocked: &[&str]| {
            let list = |domains: &[&str]| domains.iter().map(|domain| domain.to_string()).collect();
            let mut config = config(api_kind, None);
            config.tools.web_search = Some(WebSearchConfig {
                allowed_domains: list(allowed),
                blocked_domains: list(blocked),
            });
            config.validate()
        };
        let openai = ProviderApiKind::OpenAiResponses;
        let anthropic = ProviderApiKind::AnthropicMessages;
        search(openai.clone(), &["docs.rs"], &["example.com"]).unwrap();
        search(anthropic.clone(), &[], &[]).unwrap();
        search(anthropic.clone(), &[], &["example.com"]).unwrap();
        for refused in [
            search(anthropic, &["docs.rs"], &["example.com"]),
            search(ProviderApiKind::OpenAiCompletions, &[], &[]),
        ] {
            assert!(matches!(
                refused,
                Err(DomainError::ProviderCompatibility(_))
            ));
        }
        assert!(matches!(
            search(openai, &[""], &[]),
            Err(DomainError::InvariantViolation(_))
        ));
    }

    #[test]
    fn code_mode_has_two_settings_and_the_other_limits_are_fixed() {
        let defaults = CodeModeConfig::default();
        assert_eq!(defaults.limits(), CodeModeLimits::default());
        let few = CodeModeConfig {
            max_tool_calls: 3,
            ..defaults
        };
        assert_eq!(few.limits().max_outstanding_tool_calls, 3);
        for (timeout_ms, max_tool_calls, valid) in [
            (60_000, 128, true),
            (CODE_MODE_TIMEOUT_CEILING_MS, 1024, true),
            (1, 1, true),
            (0, 128, false),
            (CODE_MODE_TIMEOUT_CEILING_MS + 1, 128, false),
            (60_000, 0, false),
            (60_000, 1025, false),
        ] {
            let mut config = config(ProviderApiKind::OpenAiResponses, None);
            config.tools.code_mode = Some(CodeModeConfig {
                timeout_ms,
                max_tool_calls,
            });
            assert_eq!(config.validate().is_ok(), valid);
        }
    }

    #[test]
    fn limits_are_positive_when_set() {
        let mut valid = config(ProviderApiKind::OpenAiResponses, None);
        valid.agents = Some(AgentsConfig {
            profiles: Selection::Listed(vec!["reviewer".to_owned()]),
            limits: SubagentLimits {
                run_timeout_ms: Some(30 * 24 * 60 * 60 * 1_000),
                ..Default::default()
            },
            ..Default::default()
        });
        valid.validate().unwrap();
        let changes: [fn(&mut SessionConfig); 4] = [
            |config| config.agents.as_mut().unwrap().limits.max_depth = 0,
            |config| config.agents.as_mut().unwrap().limits.max_concurrent = 0,
            |config| config.agents.as_mut().unwrap().limits.run_timeout_ms = Some(0),
            |config| config.options.reasoning_effort = Some("  ".to_owned()),
        ];
        for change in changes {
            let mut config = valid.clone();
            change(&mut config);
            assert_invalid(&config);
        }
        valid.options.input_limit_tokens = Some(0);
        assert!(matches!(
            valid.validate(),
            Err(DomainError::ProviderCompatibility(_))
        ));
    }

    #[test]
    fn subagent_run_timeout_attenuates_as_a_minimum_where_unset_is_no_limit() {
        let with = |run_timeout_ms| SubagentLimits {
            run_timeout_ms,
            ..SubagentLimits::default()
        };
        let cases = [
            (None, None, None),
            (Some(5), None, Some(5)),
            (None, Some(7), Some(7)),
            (Some(5), Some(7), Some(5)),
            (Some(9), Some(7), Some(7)),
        ];
        for (inner, outer, expected) in cases {
            assert_eq!(
                with(inner).attenuated_by(with(outer)).run_timeout_ms,
                expected,
                "inner {inner:?} outer {outer:?}"
            );
        }
    }

    #[test]
    fn access_ladders_are_ordered_and_implied() {
        assert!(WorkspaceAccess::Edit > WorkspaceAccess::Read);
        assert!(WorkspaceAccess::Edit.allows_edit());
        assert!(!WorkspaceAccess::Read.allows_edit());
        assert!(EnvironmentAccess::Exec > EnvironmentAccess::Edit);
        assert!(EnvironmentAccess::Edit > EnvironmentAccess::Read);
        assert!(EnvironmentAccess::Exec.allows_edit());
        assert!(EnvironmentAccess::Exec.allows_exec());
        assert!(!EnvironmentAccess::Read.allows_edit());
        assert_eq!(EnvironmentAccess::Exec.describe(), "read, edit, exec");
    }

    #[test]
    fn what_is_off_is_not_written_and_the_rest_round_trips() {
        let minimal = config(ProviderApiKind::OpenAiResponses, None);
        let value = serde_json::to_value(&minimal).expect("serialize");
        let object = value.as_object().expect("config must serialize as object");
        assert_eq!(object.keys().collect::<Vec<_>>(), vec!["model"]);

        let mut full = on_machine(EnvironmentAccess::Exec);
        full.options.reasoning_effort = Some("high".to_owned());
        full.tools.timers = true;
        full.agents = Some(AgentsConfig::default());
        full.models = Selection::Listed(vec!["openai/openai:responses/gpt-test".to_owned()]);
        let value = serde_json::to_value(&full).expect("serialize");
        assert_eq!(value["agents"]["max_depth"], 2);
        let decoded: SessionConfig = serde_json::from_value(value).expect("deserialize");
        assert_eq!(decoded, full);
    }

    #[test]
    fn a_tool_choice_names_the_registry_identity_and_not_the_workflow_tool_namespace() {
        let tool = crate::ToolSpec {
            id: crate::ToolId::new("request_review"),
            kind: crate::ToolKind::Function(crate::FunctionToolSpec {
                description_ref: None,
                input_schema_ref: crate::BlobRef::from_bytes(b"{}"),
                output_schema_ref: None,
                strict: None,
                provider_options_ref: None,
            }),
            parallelism: crate::ToolParallelism::Exclusive,
            execution: Default::default(),
        };
        let tools = std::collections::BTreeMap::from([(tool.id.clone(), tool)]);
        let choice = |id: &str| ToolChoice::Specific {
            tool_id: crate::ToolId::new(id),
        };
        validate_tool_choice_for_tools(&tools, Some(&choice("request_review")))
            .expect("the registry identity is what a choice names");
        validate_tool_choice_for_tools(&tools, Some(&choice("acme.review")))
            .expect_err("a declared workflow tool id is another namespace");
    }
}
