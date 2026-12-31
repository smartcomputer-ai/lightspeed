//! How an agent is configured. A profile and a session's own configuration share this
//! structure, and the active configuration of a session is what it comes to.
use super::*;

/// The settings of an agent: the reusable part of a profile, or all of a session that has
/// no profile. Everything may be left out. What is stored is what somebody wrote; defaults
/// are filled in for the session's configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentConfig {
    /// The agent's role and the rules that always apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Omitted, the session keeps the universe's default model from its start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<AgentModel>,
    /// How the agent may use its machine. Without it, a session can't have one.
    /// Excludes `workspaces`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_use: Option<EnvironmentUse>,
    /// Workspaces that the agent works in without a machine. Excludes `environmentUse`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<Workspaces>,
    /// IDs of servers from the universe's MCP catalog. A server's record says which tools it
    /// offers and whether calls need approval. One that is disabled or gone later is left out
    /// of the runs, and the model is told.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
    /// Which agents it can start and reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Agents>,
    /// What it can look up in its universe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub universe: Option<UniverseLookup>,
    /// Models that it can ask one question at a time with `model_call`, by the IDs that
    /// `universe_list` shows: `providerId/apiKind/model`. `model` is the one that runs the agent.
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub models: Selection,
    /// What Lightspeed itself brings.
    #[serde(default, skip_serializing_if = "Tools::is_default")]
    pub tools: Tools,
}

/// A model and the options chosen for it. The provider and the API kind are fixed for the
/// lifetime of a session; the model may change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentModel {
    pub provider_id: String,
    pub api_kind: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "ModelOptions::is_default")]
    pub options: ModelOptions,
}

impl AgentModel {
    pub fn route(&self) -> ModelConfig {
        ModelConfig {
            provider_id: self.provider_id.clone(),
            api_kind: self.api_kind.clone(),
            model: self.model.clone(),
        }
    }
}

impl From<ModelConfig> for AgentModel {
    fn from(route: ModelConfig) -> Self {
        Self {
            provider_id: route.provider_id,
            api_kind: route.api_kind,
            model: route.model,
            options: ModelOptions::default(),
        }
    }
}

/// Options that apply to every request of the session. A run can set some of them for itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelOptions {
    /// Reasoning effort tier as a provider-native string (e.g. "none", "high", "xhigh",
    /// "max"); validated against the model's `reasoningEfforts` when known, else the API
    /// kind's vocabulary. Omitted, the model's default applies, else the provider's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Omitted, the model's default applies, else the adapter's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Provider processing class. Supported only by the built-in OpenAI provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processing_tier: Option<ModelProcessingTier>,
    /// Whether the model may call several tools in one turn; absent leaves the provider
    /// default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_use: Option<bool>,
    /// Input capacity of the model. Omitted, the limit known for the model applies (built-in
    /// data, the provider, or the deployment); unknown limits recover from context-length
    /// errors. Where a limit is known, a run start or steering holding one text entry over it
    /// is refused with `invalidRequest`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit_tokens: Option<u32>,
    /// Omitted, the model's default applies, else compaction managed by the harness.
    /// Disabled permits explicit API compaction but never automatic compaction or
    /// context-limit recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionPolicy>,
}

impl ModelOptions {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// Where a session works: a machine, a directory, or both.
///
/// The machine is the session's, else the profile's. The directory is the session's; else the
/// profile's, but only on the profile's own machine; else the machine's root directory. So a
/// session that sets only a directory stays on the machine of its profile.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionEnvironment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<EnvironmentId>,
    /// Where commands start and relative paths point. A relative one is below the root
    /// directory of the machine. It has to exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
}

/// How an agent may use whichever machine it works on. Nothing here is about one certain
/// machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentUse {
    pub access: EnvironmentAccess,
    /// Load instructions from `.agents/prompts` and `.lightspeed/prompts` in the session's
    /// directory, the home folder on the machine, and every connected workspace.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub instructions: bool,
    /// Find skills in `.agents/skills` and `.lightspeed/skills` in the same places.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skills: bool,
    /// Offer the MCP servers that are installed on the machine. The model searches for their
    /// tools, which are named `<server>__<tool>`. Needs `exec`.
    ///
    /// A server's process is shared by the session's calls and keeps its state, such as an
    /// open browser page, until it has been unused for a while.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mcp_servers: bool,
}

/// What an agent may do on its machine, an ordered ladder: `edit` adds file editing to
/// `read`, `exec` adds commands. Processes can write files regardless of the file tools, so
/// read-only files with commands are deliberately not expressible.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentAccess {
    Read,
    Edit,
    Exec,
}

/// Workspaces attached to a session without a machine. The file tools work in them: any
/// attachment installs the read tools, and one with `edit` adds the write tools.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Workspaces {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached: Vec<WorkspaceAttachment>,
    /// Load instructions from `.agents/prompts` and `.lightspeed/prompts` in each workspace.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub instructions: bool,
    /// Find skills in `.agents/skills` and `.lightspeed/skills` in each workspace.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skills: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceAttachment {
    /// Absolute path that the agent sees. Paths must not overlap.
    pub path: String,
    pub workspace_id: String,
    pub access: WorkspaceAccess,
}

/// Access to an attached workspace; `edit` implies `read`.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceAccess {
    Read,
    Edit,
}

/// Entries of one kind: `"all"`, or a list of IDs. An ID that doesn't exist is no error,
/// because a list outlives what it names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Selection {
    All(SelectAll),
    Listed(Vec<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SelectAll {
    All,
}

impl Selection {
    pub const ALL: Self = Self::All(SelectAll::All);

    /// Whether nothing is selected.
    pub fn is_none(&self) -> bool {
        self.listed().is_some_and(<[String]>::is_empty)
    }

    /// The IDs, unless everything is selected.
    pub fn listed(&self) -> Option<&[String]> {
        match self {
            Self::All(_) => None,
            Self::Listed(ids) => Some(ids),
        }
    }
}

impl Default for Selection {
    fn default() -> Self {
        Self::Listed(Vec::new())
    }
}

/// The agents that an agent can start and reach. Those that it starts are its children: they
/// close with it, and it can give them more work. Every open assignment counts against the
/// limit of the root session. A child can't have higher limits than its parent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Agents {
    /// Profiles that it can start.
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub profiles: Selection,
    /// Agents that are installed on machines, by their names, such as `codex`. It can start
    /// them on its own machine and on those in `universe.environments`.
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub installed: Selection,
    /// `"all"`: it can also list, read and message sessions beyond its own tree that are
    /// shared with the universe. Private sessions stay hidden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<SelectAll>,
    /// Lets it write the configuration of its children, with anything that the universe has.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub configure: bool,
    /// Lets it change its own configuration, from its next run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub configure_self: bool,
    /// A child at depth `d` may spawn only while `d + 1 <= maxDepth`. 2 unless given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    /// Outstanding assignments across the delegation tree. 8 unless given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
    /// Deadline for each run of a child in milliseconds. No limit unless given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_timeout_ms: Option<u64>,
}

/// What an agent can find with `universe_list` and `universe_read`. Profiles follow from
/// `agents.profiles`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UniverseLookup {
    /// Environments that it can find and choose for its children. Its own always counts.
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub environments: Selection,
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub mcp_servers: Selection,
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub workspaces: Selection,
}

/// What Lightspeed itself brings. Each is off unless named.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Tools {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub web_fetch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search: Option<WebSearch>,
    /// Lets the agent wait for a time with `sleep`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timers: bool,
    /// Lets the agent write JavaScript that calls the session's tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_mode: Option<CodeMode>,
}

impl Tools {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// Searches with the model provider. Anthropic accepts only one of the two lists.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebSearch {
    /// Empty means all domains.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_domains: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodeMode {
    /// Total time of a script, including the tools it waits for; at most 600,000. 60,000
    /// unless given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Calls per script, at most 1,024. 128 unless given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_calls: Option<u32>,
}

/// The configuration that the runs of a session use: what its profile or its own
/// comes to, with defaults filled in. It is only read. Change it with `session/config/put` and
/// `session/environment/put`. The instructions are in the session's context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActiveConfig {
    pub model: AgentModel,
    /// The machine that the session works on. Absent if it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<SessionEnvironment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_use: Option<EnvironmentUse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<Workspaces>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Agents>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub universe: Option<UniverseLookup>,
    #[serde(default, skip_serializing_if = "Selection::is_none")]
    pub models: Selection,
    #[serde(default, skip_serializing_if = "Tools::is_default")]
    pub tools: Tools,
}

/// The profile that a session uses. With neither `revision` nor `follow`, it stays on the
/// revision that is current at that moment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionProfile {
    pub profile_id: ProfileId,
    /// Stay on this revision. Excludes `follow`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Always use the latest revision, from the next run after it was saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub follow: bool,
}

/// How the active configuration of a session relates to what somebody chose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigStatus {
    /// What the active configuration was made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<ConfigOriginView>,
    /// Something newer is there, and the next run looks at it.
    #[serde(default)]
    pub pending: bool,
    /// What did not fit. The session continues with its last working configuration and tries
    /// again with every run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<ConfigRefusalView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOriginView {
    pub config_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<ProfileId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConfigRefusalView {
    pub origin: ConfigOriginView,
    pub message: String,
}

/// Exactly one of `profile` and `config`. A session can go from one to the other at any time,
/// also to another profile. It takes effect in the next run that starts, also if a run is
/// active or queued. What doesn't fit is refused, and nothing is saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionConfigPutParams {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<SessionProfile>,
    /// Replaces everything that the session had from its profile, also the machine of the
    /// profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<AgentConfig>,
    /// Also choose where the session works, checked and saved together with the rest. Absent
    /// keeps the session's own choice, and null removes it.
    #[serde(
        default,
        deserialize_with = "given_or_null",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(schema_with = "nullable_environment_schema")]
    pub environment: Option<Option<SessionEnvironment>>,
    /// Refuse if `configRevision` of the session is another one; absent replaces unconditionally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_config_revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigPutResponse {
    pub session: SessionMutationView,
}

/// Chooses where the session works. It takes effect in the next run that starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionEnvironmentPutParams {
    pub session_id: SessionId,
    /// Null removes the session's own choice, so that the one of its profile counts again.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required, schema_with = "nullable_environment_schema")]
    pub environment: Option<SessionEnvironment>,
    /// Refuse if `configRevision` of the session is another one; absent replaces unconditionally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_config_revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionEnvironmentPutResponse {
    pub session: SessionMutationView,
}

/// A required field loses its null otherwise.
fn nullable_environment_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let environment = generator.subschema_for::<SessionEnvironment>();
    schemars::json_schema!({ "anyOf": [environment, { "type": "null" }] })
}

/// Tells a field that is absent from one that is null.
fn given_or_null<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<SessionEnvironment>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}
