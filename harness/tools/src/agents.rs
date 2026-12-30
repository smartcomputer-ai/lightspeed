//! The contracts of `agent_start` and `agent_assign`. Both answer at once with a promise for
//! the result, and are system workflow-tool bindings whose start-on-call recipe runs the
//! execution workflow. The session runtime only admits the call, pins the grant and hands the
//! invocation to the generic start machinery.

use crate::catalog::{
    SUBAGENT_CATALOG_CONTEXT_KEY, catalog_context_input, catalog_publication_command,
};
use harness::{
    BlobRef, ContextEntryInput, CoreAgentCommand, SubagentLimits,
    storage::{BlobStore, BlobStoreError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{ToolError, ToolResult};

pub const AGENT_START_TOOL_NAME: &str = "agent_start";
pub const AGENT_ASSIGN_TOOL_NAME: &str = "agent_assign";
pub const AGENT_START_TOOL_ID: &str = "agent.start";
pub const AGENT_ASSIGN_TOOL_ID: &str = "agent.assign";
pub const AGENT_START_WORKFLOW_TOOL_ID: &str = "agent-start";
pub const AGENT_ASSIGN_WORKFLOW_TOOL_ID: &str = "agent-assign";
pub const AGENT_START_WORKFLOW_SEMANTIC_TYPE: &str = "lightspeed.agent.start.v1";
pub const AGENT_ASSIGN_WORKFLOW_SEMANTIC_TYPE: &str = "lightspeed.agent.assign.v1";
pub const SUBAGENT_WORKFLOW_TYPE: &str = "SubagentExecutionWorkflow";
pub const MAX_SUBAGENT_INPUT_BYTES: usize = 256 * 1024;
pub const MAX_SUBAGENT_LABEL_BYTES: usize = 200;

pub(crate) const CONFIG_DESCRIPTION: &str = "Complete configuration. Fields include instructions, model, environmentUse, workspaces, mcpServers, agents, universe and tools. For an example, call universe_read with kind=profile and an allowed profile ID, then adapt value.config. Environment and workspace references accept handles such as @e2 and @w3 or full IDs.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentToolKind {
    Start,
    Assign,
}

impl SubagentToolKind {
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::Start => AGENT_START_TOOL_NAME,
            Self::Assign => AGENT_ASSIGN_TOOL_NAME,
        }
    }

    pub fn builtin_tool_id(self) -> &'static str {
        match self {
            Self::Start => AGENT_START_TOOL_ID,
            Self::Assign => AGENT_ASSIGN_TOOL_ID,
        }
    }

    pub fn workflow_tool_id(self) -> &'static str {
        match self {
            Self::Start => AGENT_START_WORKFLOW_TOOL_ID,
            Self::Assign => AGENT_ASSIGN_WORKFLOW_TOOL_ID,
        }
    }

    pub fn semantic_type(self) -> &'static str {
        match self {
            Self::Start => AGENT_START_WORKFLOW_SEMANTIC_TYPE,
            Self::Assign => AGENT_ASSIGN_WORKFLOW_SEMANTIC_TYPE,
        }
    }

    pub fn from_binding(tool_id: &str, semantic_type: &str) -> Option<Self> {
        [Self::Start, Self::Assign].into_iter().find(|kind| {
            kind.workflow_tool_id() == tool_id && kind.semantic_type() == semantic_type
        })
    }
}

pub fn is_subagent_workflow_tool_id(tool_id: &str) -> bool {
    matches!(
        tool_id,
        AGENT_START_WORKFLOW_TOOL_ID | AGENT_ASSIGN_WORKFLOW_TOOL_ID
    )
}

/// Where an agent works, as a tool argument.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
}

impl EnvironmentArgs {
    pub fn validate(&self) -> ToolResult<()> {
        if self.environment_id.is_none() && self.directory.is_none() {
            return Err(invalid(
                "environment needs an environment_id, a directory or both",
            ));
        }
        if let Some(id) = &self.environment_id {
            harness::EnvironmentId::try_new(id.clone())
                .map_err(|error| invalid(format!("environment.environment_id: {error}")))?;
        }
        if self
            .directory
            .as_ref()
            .is_some_and(|directory| directory.trim().is_empty() || directory.contains('\0'))
        {
            return Err(invalid("environment.directory must be a nonempty path"));
        }
        Ok(())
    }

    pub(crate) fn schema(description: &str) -> Value {
        json!({
            "type": "object",
            "description": description,
            "properties": {
                "environment_id": { "type": "string", "description": "Environment handle such as @e2 or full ID." },
                "directory": {
                    "type": "string",
                    "description": "Has to exist. A relative one is below the environment's root directory."
                }
            },
            "additionalProperties": false
        })
    }
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidRequest {
        message: message.into(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStartArgs {
    /// The first work.
    pub input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// A configuration in the spelling of the API, checked by the runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_agent: Option<String>,
    /// Options of an installed agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<std::collections::BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<EnvironmentArgs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl AgentStartArgs {
    pub fn validate(&self) -> ToolResult<()> {
        match (&self.profile, &self.config, &self.installed_agent) {
            (Some(profile), None, None) if !profile.trim().is_empty() => {}
            (None, Some(config), None) if config.is_object() => {}
            (None, Some(_), None) => return Err(invalid("config must be an object")),
            (None, None, Some(agent)) => {
                environment_protocol::ids::ServerName::new(agent)
                    .map_err(|error| invalid(format!("installed_agent: {error}")))?;
            }
            _ => {
                return Err(invalid(
                    "choose exactly one of profile, config or installed_agent",
                ));
            }
        }
        if self.options.is_some() && self.installed_agent.is_none() {
            return Err(invalid(
                "options belong to an installed_agent. Model options of other agents are in config.model.options",
            ));
        }
        validate_input(&self.input)?;
        if let Some(environment) = &self.environment {
            environment.validate()?;
        }
        if let Some(label) = &self.label {
            crate::agent_rename::validate_session_name("label", label)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentAssignArgs {
    /// An open child of the calling session.
    pub session_id: String,
    pub input: String,
}

impl AgentAssignArgs {
    pub fn validate(&self) -> ToolResult<harness::SessionId> {
        validate_input(&self.input)?;
        harness::SessionId::try_new(&self.session_id)
            .map_err(|_| invalid("session_id must be the ID of one of your children"))
    }
}

fn validate_input(input: &str) -> ToolResult<()> {
    if input.trim().is_empty() {
        return Err(invalid("input must not be empty"));
    }
    if input.len() > MAX_SUBAGENT_INPUT_BYTES {
        return Err(invalid(format!(
            "input must be at most {MAX_SUBAGENT_INPUT_BYTES} bytes"
        )));
    }
    Ok(())
}

/// What the runtime pins when it admits a call: who calls, and what it was granted then. The
/// prepare activity reads this through the invocation's execution context. A later change of
/// the caller or a repeated activity never changes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentExecutionContext {
    pub version: u32,
    pub parent_session_id: String,
    pub parent_run_id: u64,
    pub target: SubagentTarget,
    /// The caller's limits. The prepare activity narrows them by those of its own origin.
    pub grant_limits: SubagentLimits,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubagentTarget {
    Profile {
        profile_id: String,
        /// The machine in the call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment: Option<EnvironmentArgs>,
        /// Where the caller works. The child starts there if neither the call nor its
        /// profile names a machine.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caller_environment: Option<harness::SessionEnvironment>,
    },
    Config {
        /// Complete, so it has nothing to fall back to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment: Option<harness::SessionEnvironment>,
    },
    External {
        external: harness::SubagentExternalConfig,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        directory: Option<String>,
    },
    Child {
        session_id: String,
    },
}

impl SubagentExecutionContext {
    pub const VERSION: u32 = 4;

    pub fn new(
        parent_session_id: String,
        parent_run_id: u64,
        target: SubagentTarget,
        grant_limits: SubagentLimits,
    ) -> Self {
        Self {
            version: Self::VERSION,
            parent_session_id,
            parent_run_id,
            target,
            grant_limits,
        }
    }
}

/// The child's result as the parent sees it, the payload of the promise.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct SubagentResultEnvelope {
    pub agent: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub status: SubagentResultStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Recorded attachments explicitly referenced by the child's final answer.
    /// Only media becomes native model input; file references remain metadata.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::attachments::Attachment>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubagentResultStatus {
    Completed,
    Failed,
    Cancelled,
    Deadline,
}

pub const SUBAGENT_CATALOG_SCHEMA_VERSION: &str = "lightspeed.agents.catalog.v1";

/// The allowed profiles, the agents that the machine advertises, and the reachable
/// sessions. Changes append a catalog entry at the next context refresh.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentCatalogSnapshot {
    pub schema_version: String,
    /// Whether the session can start agents at all.
    pub can_start: bool,
    /// Every profile can be started, so none is listed here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_profiles: bool,
    /// The session can supply its own configuration for a child and change it later.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_config: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub configure_self: bool,
    /// List, read and message sessions shared outside the caller's tree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_sessions: bool,
    /// Allowed names on selectable machines, separate from local discovery.
    #[serde(default, skip_serializing_if = "harness::Selection::is_none")]
    pub installed_elsewhere: harness::Selection,
    pub agents: Vec<SubagentCatalogAgent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub environment_agents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<crate::agent_list::AgentDirectoryEntry>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more_sessions: bool,
    pub limits: SubagentLimits,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentCatalogAgent {
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// True when the registry confirmed that the allowlisted profile does not exist.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missing: bool,
}

impl SubagentCatalogSnapshot {
    pub fn new(
        mut agents: Vec<SubagentCatalogAgent>,
        mut environment_agents: Vec<String>,
        limits: SubagentLimits,
    ) -> Self {
        agents.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
        environment_agents.sort();
        Self {
            schema_version: SUBAGENT_CATALOG_SCHEMA_VERSION.to_owned(),
            can_start: !agents.is_empty() || !environment_agents.is_empty(),
            all_profiles: false,
            own_config: false,
            configure_self: false,
            shared_sessions: false,
            installed_elsewhere: Default::default(),
            agents,
            environment_agents,
            sessions: Vec::new(),
            more_sessions: false,
            limits,
        }
    }
}

pub async fn subagent_catalog_context_input(
    blobs: &dyn BlobStore,
    snapshot: &SubagentCatalogSnapshot,
    snapshot_ref: BlobRef,
) -> Result<ContextEntryInput, BlobStoreError> {
    catalog_context_input(
        blobs,
        "Agent catalog",
        crate::agent_catalog_text::agent_catalog_text(snapshot),
        snapshot_ref,
    )
    .await
}

#[derive(Debug, thiserror::Error)]
pub enum SubagentCatalogError {
    #[error(transparent)]
    BlobStore(#[from] BlobStoreError),

    #[error("failed to encode subagent catalog: {message}")]
    Encode { message: String },
}

/// Write the snapshot to CAS and return the upsert when it differs from the
/// active entry (content-addressed, so an unchanged catalog is a no-op).
pub async fn prepare_subagent_catalog_publication(
    blobs: &dyn BlobStore,
    current: Option<&ContextEntryInput>,
    snapshot: &SubagentCatalogSnapshot,
) -> Result<Option<CoreAgentCommand>, SubagentCatalogError> {
    let bytes = serde_json::to_vec(snapshot).map_err(|error| SubagentCatalogError::Encode {
        message: error.to_string(),
    })?;
    let catalog_ref = blobs.put_bytes(bytes).await?;
    let entry = subagent_catalog_context_input(blobs, snapshot, catalog_ref).await?;
    Ok(catalog_publication_command(
        current,
        SUBAGENT_CATALOG_CONTEXT_KEY,
        entry,
    ))
}

pub fn subagent_tool_definition(
    kind: SubagentToolKind,
) -> ToolResult<crate::runtime::FunctionDefinition> {
    let input =
        |description: &str| json!({ "type": "string", "minLength": 1, "description": description });
    // The generic completion contract of workflow tools describes the answer.
    Ok(match kind {
        SubagentToolKind::Start => crate::runtime::FunctionDefinition::new(
            kind.tool_name(),
            "Start a child agent. Supply input and exactly one of profile, config or installed_agent. If custom configuration is allowed, `config: {}` uses the universe's default model with no optional capabilities. Returns at once with a session_id (such as @s12) and a promise. Calls can run in parallel. Use `await` or detach before your run ends, or the work is cancelled. The child stays open for agent_assign until you use agent_close or this session closes.",
            json!({
                "type": "object",
                "properties": {
                    "input": input("The work. The agent knows nothing of this conversation, so give it the context and the expected result."),
                    "profile": {
                        "type": "string",
                        "description": "ID of a profile you can start."
                    },
                    "config": {
                        "type": "object",
                        "description": format!("{CONFIG_DESCRIPTION} Omitted capabilities are off.")
                    },
                    "installed_agent": {
                        "type": "string",
                        "description": "Name of an agent that is installed on the environment, such as codex."
                    },
                    "options": {
                        "type": "object",
                        "description": "Options of an installed_agent, by their IDs. Its first work fails with the possible ones if one is wrong."
                    },
                    "environment": EnvironmentArgs::schema("Where the child works. With a custom config, setting environment requires config.environmentUse. If the child uses a machine and you omit environment, it uses the profile's machine or falls back to yours."),
                    "label": {
                        "type": "string",
                        "minLength": 1,
                        "description": format!("A short name for the agent, up to {MAX_SUBAGENT_LABEL_BYTES} bytes.")
                    }
                },
                "required": ["input"],
                "additionalProperties": false
            }),
        ),
        SubagentToolKind::Assign => crate::runtime::FunctionDefinition::new(
            kind.tool_name(),
            "Give one of your children more work. It keeps its conversation, and the work queues if it is busy. Returns at once with a promise, as agent_start.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "minLength": 1, "description": "Session handle such as @s12 or full ID of an open child." },
                    "input": input("The work. The agent remembers its earlier work, but nothing of this conversation.")
                },
                "required": ["session_id", "input"],
                "additionalProperties": false
            }),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(value: Value) -> ToolResult<()> {
        serde_json::from_value::<AgentStartArgs>(value)
            .map_err(|error| invalid(error.to_string()))?
            .validate()
    }

    #[test]
    fn a_start_names_exactly_one_agent() {
        for valid in [
            json!({"profile": "reviewer", "input": "Review", "label": "Reviewer"}),
            json!({"config": {}, "input": "Review"}),
            json!({"config": {"instructions": "Be brief"}, "input": "Review"}),
            json!({"installed_agent": "codex", "options": {"model": "fast"}, "input": "Review"}),
            json!({"profile": "reviewer", "input": "Review", "environment": {"directory": "shop"}}),
        ] {
            start(valid).unwrap();
        }
        for refused in [
            json!({"input": "Review"}),
            json!({"profile": " ", "input": "Review"}),
            json!({"profile": "reviewer", "config": {}, "input": "Review"}),
            json!({"profile": "reviewer", "installed_agent": "codex", "input": "Review"}),
            json!({"config": "reviewer", "input": "Review"}),
            json!({"installed_agent": "bad id", "input": "Review"}),
            json!({"profile": "reviewer", "options": {}, "input": "Review"}),
            json!({"profile": "reviewer", "input": "  "}),
            json!({"profile": "reviewer", "input": "a".repeat(MAX_SUBAGENT_INPUT_BYTES + 1)}),
            json!({"profile": "reviewer", "input": "Review", "environment": {}}),
            json!({"profile": "reviewer", "input": "Review", "environment": {"directory": " "}}),
            json!({"profile": "reviewer", "input": "Review", "label": "review\u{0}er"}),
            json!({"profile": "reviewer", "input": "Review", "label": "a".repeat(MAX_SUBAGENT_LABEL_BYTES + 1)}),
            json!({"profile": "reviewer", "input": "Review", "wait": true}),
        ] {
            let shown = refused.to_string();
            assert!(start(refused).is_err(), "{shown:.120}");
        }
    }

    #[test]
    fn an_assignment_names_a_session_and_work() {
        let assign = |value: Value| {
            serde_json::from_value::<AgentAssignArgs>(value)
                .map_err(|error| invalid(error.to_string()))?
                .validate()
        };
        let id = assign(json!({"session_id": "child-1", "input": "Check the fix"})).unwrap();
        assert_eq!(id.as_str(), "child-1");
        for refused in [
            json!({"session_id": "", "input": "Check"}),
            json!({"session_id": "child-1", "input": " "}),
            json!({"session_id": "child-1", "input": "Check", "label": "x"}),
            json!({"input": "Check"}),
        ] {
            assert!(assign(refused).is_err());
        }
    }

    #[test]
    fn binding_identity_round_trips() {
        for kind in [SubagentToolKind::Start, SubagentToolKind::Assign] {
            assert_eq!(
                SubagentToolKind::from_binding(kind.workflow_tool_id(), kind.semantic_type()),
                Some(kind)
            );
            let definition = subagent_tool_definition(kind).unwrap();
            assert_eq!(definition.name.as_str(), kind.tool_name());
            jsonschema::validator_for(&definition.input_schema).unwrap();
        }
        assert_eq!(
            SubagentToolKind::from_binding(AGENT_START_WORKFLOW_TOOL_ID, "other"),
            None
        );
    }
}
