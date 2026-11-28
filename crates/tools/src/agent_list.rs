//! Discovery of the sessions available to a native agent.
use crate::{definitions::output_schema_for, runtime::FunctionDefinition};
use harness::storage::{SessionActivity, SessionEngine};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const AGENT_LIST_TOOL_ID: &str = "subagent.list";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentListArgs {
    pub after: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentRelation {
    Parent,
    Child,
    Sibling,
}

/// Fields shared by the static directory and the live listing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentDirectoryEntry {
    pub session_id: String,
    pub relation: AgentRelation,
    #[schemars(with = "String")]
    pub engine: SessionEngine,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub agent: Option<String>,
    /// For an external child, the environment on which this agent is pinned.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub environment_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub label: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AgentListEntry {
    #[serde(flatten)]
    pub session: AgentDirectoryEntry,
    #[schemars(with = "String")]
    pub activity: SessionActivity,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct AgentListOutput {
    pub agents: Vec<AgentListEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_after: Option<String>,
}

pub(crate) fn definition() -> FunctionDefinition {
    FunctionDefinition::new(
        "agent_list",
        "List reachable open parent, child and sibling sessions, including their session IDs and current activity. Only direct children can receive a new assignment from you. Pass next_after as after to read the next page.",
        json!({
            "type": "object",
            "properties": {"after": {"type": "string", "description": "Session ID returned as next_after on the previous page."}},
            "additionalProperties": false
        }),
    ).with_output_schema(output_schema_for::<AgentListOutput>())
}
