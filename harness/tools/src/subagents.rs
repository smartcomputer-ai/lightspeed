//! Sub-agent tool contracts: `agent_run` (joined completion, result inline)
//! and `agent_delegate` (promise completion, joined with `await`). Both are
//! system workflow-tool bindings whose start-on-call recipe runs the
//! sub-agent execution workflow; the session runtime only admits the call,
//! pins the grant, and hands the invocation to the generic start machinery.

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

pub const AGENT_RUN_TOOL_NAME: &str = "agent_run";
pub const AGENT_DELEGATE_TOOL_NAME: &str = "agent_delegate";
pub const AGENT_DELEGATE_TOOL_ID: &str = "subagent.delegate";
pub const AGENT_RUN_WORKFLOW_TOOL_ID: &str = "subagent-run";
pub const AGENT_DELEGATE_WORKFLOW_TOOL_ID: &str = "subagent-delegate";
pub const AGENT_RUN_WORKFLOW_SEMANTIC_TYPE: &str = "lightspeed.subagent.run.v1";
pub const AGENT_DELEGATE_WORKFLOW_SEMANTIC_TYPE: &str = "lightspeed.subagent.delegate.v1";
pub const SUBAGENT_WORKFLOW_TYPE: &str = "SubagentExecutionWorkflow";
pub const MAX_SUBAGENT_INPUT_BYTES: usize = 256 * 1024;
pub const MAX_SUBAGENT_LABEL_BYTES: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentToolKind {
    Run,
    Delegate,
}

impl SubagentToolKind {
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::Run => AGENT_RUN_TOOL_NAME,
            Self::Delegate => AGENT_DELEGATE_TOOL_NAME,
        }
    }

    pub fn builtin_tool_id(self) -> &'static str {
        match self {
            Self::Run => "subagent.run",
            Self::Delegate => AGENT_DELEGATE_TOOL_ID,
        }
    }

    pub fn workflow_tool_id(self) -> &'static str {
        match self {
            Self::Run => AGENT_RUN_WORKFLOW_TOOL_ID,
            Self::Delegate => AGENT_DELEGATE_WORKFLOW_TOOL_ID,
        }
    }

    pub fn semantic_type(self) -> &'static str {
        match self {
            Self::Run => AGENT_RUN_WORKFLOW_SEMANTIC_TYPE,
            Self::Delegate => AGENT_DELEGATE_WORKFLOW_SEMANTIC_TYPE,
        }
    }

    pub fn from_binding(tool_id: &str, semantic_type: &str) -> Option<Self> {
        match (tool_id, semantic_type) {
            (AGENT_RUN_WORKFLOW_TOOL_ID, AGENT_RUN_WORKFLOW_SEMANTIC_TYPE) => Some(Self::Run),
            (AGENT_DELEGATE_WORKFLOW_TOOL_ID, AGENT_DELEGATE_WORKFLOW_SEMANTIC_TYPE) => {
                Some(Self::Delegate)
            }
            _ => None,
        }
    }
}

pub fn is_subagent_workflow_tool_id(tool_id: &str) -> bool {
    matches!(
        tool_id,
        AGENT_RUN_WORKFLOW_TOOL_ID | AGENT_DELEGATE_WORKFLOW_TOOL_ID
    )
}

/// Model arguments of `agent_run` and `agent_delegate`; identical on purpose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCallArgs {
    /// Native profile ID from the session's sub-agent catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// An agent advertised by a specific environment in the catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_agent: Option<harness::SubagentExternalConfig>,
    /// An existing direct child of this parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    /// The brief for this assignment.
    pub input: String,
    /// Set the child's display name. Omit to keep an existing name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl AgentCallArgs {
    pub fn validate(&self) -> ToolResult<()> {
        match (&self.agent, &self.environment_agent, &self.child_session_id) {
            (Some(agent), None, None) if !agent.trim().is_empty() => {}
            (None, Some(target), None) => {
                harness::EnvironmentId::try_new(&target.environment_id).map_err(|error| {
                    ToolError::InvalidRequest {
                        message: error.to_string(),
                    }
                })?;
                environment_protocol::ids::ServerName::new(&target.agent_id).map_err(|error| {
                    ToolError::InvalidRequest {
                        message: error.to_string(),
                    }
                })?;
            }
            (None, None, Some(id)) if harness::SessionId::try_new(id).is_ok() => {}
            _ => {
                return Err(ToolError::InvalidRequest {
                    message: "choose exactly one of agent, environment_agent or child_session_id."
                        .to_owned(),
                });
            }
        }
        if self.input.trim().is_empty() {
            return Err(ToolError::InvalidRequest {
                message: "input must be a non-empty brief".to_owned(),
            });
        }
        if self.input.len() > MAX_SUBAGENT_INPUT_BYTES {
            return Err(ToolError::InvalidRequest {
                message: format!("input must be at most {MAX_SUBAGENT_INPUT_BYTES} bytes"),
            });
        }
        if let Some(label) = &self.label {
            crate::session_rename::validate_session_name("label", label)?;
        }
        Ok(())
    }
}

/// Runtime-owned facts pinned when a sub-agent call is admitted: the grant
/// as admitted for the batch and the parent identity. The execution's
/// prepare activity reads this through the invocation's opaque execution
/// context; it is not part of the model-facing schema.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentExecutionContext {
    pub version: u32,
    pub parent_session_id: String,
    pub parent_run_id: u64,
    pub agent_profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<harness::SubagentExternalConfig>,
    /// Working directory on the target attachment captured for a newly launched external child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_working_directory: Option<String>,
    /// The parent's grant limits at admission; the prepare activity
    /// attenuates them by the parent's own origin.
    pub grant_limits: SubagentLimits,
    /// The parent's active environment at admission, or its absence. An
    /// `inherit` attachment in the child's profile resolves against this
    /// captured value, so a parent switch after admission or an activity
    /// retry never changes what the child inherits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_active_environment_id: Option<String>,
}

impl SubagentExecutionContext {
    pub const VERSION: u32 = 2;

    pub fn new(
        parent_session_id: String,
        parent_run_id: u64,
        agent_profile_id: String,
        grant_limits: SubagentLimits,
        parent_active_environment_id: Option<String>,
    ) -> Self {
        Self {
            version: Self::VERSION,
            parent_session_id,
            parent_run_id,
            agent_profile_id,
            child_session_id: None,
            external: None,
            external_working_directory: None,
            grant_limits,
            parent_active_environment_id,
        }
    }
}

/// The child's result as the parent sees it: inline for `agent_run`, as the
/// `await` payload for `agent_delegate`.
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

pub const SUBAGENT_CATALOG_SCHEMA_VERSION: &str = "lightspeed.subagents.catalog.v3";

/// The allowed native profiles, advertised environment agents and reachable
/// sessions. Changes append a catalog entry at the next context refresh.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentCatalogSnapshot {
    pub schema_version: String,
    pub agents: Vec<SubagentCatalogAgent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_agents: Vec<harness::SubagentExternalConfig>,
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
        mut external_agents: Vec<harness::SubagentExternalConfig>,
        limits: SubagentLimits,
    ) -> Self {
        agents.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
        external_agents.sort_by(|a, b| {
            (&a.environment_id, &a.agent_id).cmp(&(&b.environment_id, &b.agent_id))
        });
        Self {
            schema_version: SUBAGENT_CATALOG_SCHEMA_VERSION.to_owned(),
            agents,
            external_agents,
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
        "Sub-agent catalog",
        crate::subagent_catalog_text::subagent_catalog_text(snapshot),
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
    let description = match kind {
        SubagentToolKind::Run => {
            "Assign work to a child and wait for its result. Multiple calls in one turn run in parallel and return together."
        }
        SubagentToolKind::Delegate => {
            "Assign work and keep going. Reuse the returned session_id as child_session_id for repeated assignments in the same conversation. Await the promise for the result or setup failure. Detach pending work before ending your run or it is cancelled."
        }
    };
    let definition = crate::runtime::FunctionDefinition::new(
        kind.tool_name(),
        description,
        agent_call_input_schema(),
    );
    Ok(match kind {
        SubagentToolKind::Run => {
            definition.with_output_schema(crate::definitions::output_schema_for::<
                SubagentResultEnvelope,
            >())
        }
        // The generic workflow completion contract determines the acknowledgement.
        SubagentToolKind::Delegate => definition,
    })
}

fn agent_call_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agent": {
                "type": "string",
                "description": "New native child: profile ID from the catalog. Choose exactly one of agent, environment_agent or child_session_id."
            },
            "environment_agent": {
                "type": "object",
                "description": "New external child: copy an advertised environment_id and agent_id pair.",
                "properties": {
                    "environment_id": { "type": "string" },
                    "agent_id": { "type": "string" }
                },
                "required": ["environment_id", "agent_id"],
                "additionalProperties": false
            },
            "child_session_id": {
                "type": "string",
                "description": "Reuse an open direct child by session_id, preserving its conversation. Work queues if busy."
            },
            "input": {
                "type": "string",
                "description": "Give the child a self-contained brief with the context and expected result."
            },
            "label": {
                "type": "string",
                "minLength": 1,
                "description": format!("Set or replace the child's display name (up to {MAX_SUBAGENT_LABEL_BYTES} bytes) when assigned, even if queued. Omit to keep its current name. Keep a user-assigned name unless there is a compelling reason to change it.")
            }
        },
        "required": ["input"],
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_with_a_nul_is_a_tool_error_the_model_can_correct() {
        let args: AgentCallArgs = serde_json::from_value(json!({
            "agent": "reviewer",
            "input": "x",
            "label": "review\u{0}er"
        }))
        .expect("decode");
        assert!(matches!(
            args.validate(),
            Err(ToolError::InvalidRequest { .. })
        ));
    }

    #[test]
    fn args_reject_blank_agent_and_input_and_unknown_fields() {
        let ok: AgentCallArgs = serde_json::from_value(json!({
            "agent": "reviewer",
            "input": "review PR 1234",
            "label": "reviewer: PR 1234"
        }))
        .expect("decode");
        ok.validate().expect("valid");
        let blank: AgentCallArgs =
            serde_json::from_value(json!({ "agent": " ", "input": "x" })).expect("decode");
        assert!(matches!(
            blank.validate(),
            Err(ToolError::InvalidRequest { .. })
        ));
        assert!(
            serde_json::from_value::<AgentCallArgs>(json!({
                "agent": "reviewer",
                "input": "x",
                "wait": true
            }))
            .is_err()
        );
    }

    #[test]
    fn repeated_assignments_validate_labels_and_reject_caller_supplied_sources() {
        let child = json!({"child_session_id": "child-1", "input": "Review"});
        let mut call = child.clone();
        call["label"] = json!("é".repeat(MAX_SUBAGENT_LABEL_BYTES / 2));
        serde_json::from_value::<AgentCallArgs>(call.clone())
            .unwrap()
            .validate()
            .unwrap();
        call["label_source"] = json!("user");
        assert!(serde_json::from_value::<AgentCallArgs>(call).is_err());
        for label in [
            "  ".into(),
            "x\0y".into(),
            "a".repeat(MAX_SUBAGENT_LABEL_BYTES + 1),
        ] {
            let mut call = child.clone();
            call["label"] = json!(label);
            assert!(matches!(
                serde_json::from_value::<AgentCallArgs>(call)
                    .unwrap()
                    .validate(),
                Err(ToolError::InvalidRequest { .. })
            ));
        }
    }

    #[test]
    fn exactly_one_target_is_required() {
        let child = json!({"child_session_id": "child-1", "input": "Review the fix"});
        assert!(
            serde_json::from_value::<AgentCallArgs>(child)
                .unwrap()
                .validate()
                .is_ok()
        );
        let environment_agent = json!({"environment_id": "dev", "agent_id": "codex"});
        let external: AgentCallArgs = serde_json::from_value(
            json!({"environment_agent": environment_agent, "input": "Review", "label": "Reviewer"}),
        )
        .unwrap();
        external.validate().expect("environment target");
        for invalid in [
            json!({"environment_agent": environment_agent, "agent": "codex", "input": "Review"}),
            json!({"environment_agent": environment_agent, "child_session_id": "child-1", "input": "Review"}),
            json!({"environment_agent": {"environment_id": "", "agent_id": "codex"}, "input": "Review"}),
            json!({"environment_agent": {"environment_id": "dev", "agent_id": "bad id"}, "input": "Review"}),
            json!({"input": "Review"}),
            json!({"child_session_id": "child-1", "agent": "reviewer", "input": "Review"}),
        ] {
            assert!(
                serde_json::from_value::<AgentCallArgs>(invalid)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }

    #[test]
    fn binding_identity_round_trips() {
        for kind in [SubagentToolKind::Run, SubagentToolKind::Delegate] {
            assert_eq!(
                SubagentToolKind::from_binding(kind.workflow_tool_id(), kind.semantic_type()),
                Some(kind)
            );
            let bundle = subagent_tool_definition(kind).expect("bundle");
            assert_eq!(bundle.name.as_str(), kind.tool_name());
        }
        assert_eq!(
            SubagentToolKind::from_binding(AGENT_RUN_WORKFLOW_TOOL_ID, "other"),
            None
        );
    }
}
