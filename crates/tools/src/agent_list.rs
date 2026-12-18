//! Discovery of the sessions available to a native agent.
use crate::{definitions::output_schema_for, runtime::FunctionDefinition};
use harness::storage::{DisplayNameSource, SessionActivity, SessionEngine};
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

/// Older names and user-supplied names may exceed the agent label limit.
pub fn bounded_label(label: &str) -> std::borrow::Cow<'_, str> {
    let limit = crate::subagents::MAX_SUBAGENT_LABEL_BYTES;
    if label.len() <= limit {
        return label.into();
    }
    let end = label.floor_char_boundary(limit - '…'.len_utf8());
    format!("{}…", &label[..end]).into()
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
    /// Who chose this label, when known (user, agent or system).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[schemars(with = "Option<String>")]
    pub label_source: Option<DisplayNameSource>,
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
        "List open parent, child and sibling sessions with IDs, labels, who chose them and current activity. Only direct children can take assignments from you.",
        json!({
            "type": "object",
            "properties": {"after": {"type": "string", "description": "Session ID returned as next_after on the previous page."}},
            "additionalProperties": false
        }),
    ).with_output_schema(output_schema_for::<AgentListOutput>())
}
