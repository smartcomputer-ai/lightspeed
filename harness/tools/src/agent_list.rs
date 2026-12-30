//! Finding the sessions that a native agent can see.
use crate::{definitions::output_schema_for, runtime::FunctionDefinition};
use harness::storage::{DisplayNameSource, SessionActivity, SessionEngine};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const AGENT_LIST_TOOL_ID: &str = "agent.list";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentListArgs {
    #[serde(default)]
    pub scope: AgentListScope,
    pub query: Option<String>,
    pub after: Option<String>,
}

pub const MAX_QUERY_BYTES: usize = 200;

impl AgentListArgs {
    pub fn validate(&self) -> crate::ToolResult<()> {
        validate_query(self.query.as_deref())
    }
}

pub fn validate_query(query: Option<&str>) -> crate::ToolResult<()> {
    if query.is_some_and(|query| {
        query.trim().is_empty() || query.len() > MAX_QUERY_BYTES || query.contains('\0')
    }) {
        return Err(crate::ToolError::InvalidRequest {
            message: format!("query must have 1 to {MAX_QUERY_BYTES} bytes"),
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentListScope {
    /// Everything under the same root.
    #[default]
    Tree,
    /// Also what is shared with the universe.
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentRelation {
    Parent,
    Child,
    Sibling,
    /// Elsewhere in the same tree.
    Tree,
    /// Outside of the tree.
    Other,
}

/// Older names and user-supplied names may exceed the agent label limit.
pub fn bounded_label(label: &str) -> std::borrow::Cow<'_, str> {
    let limit = crate::agents::MAX_SUBAGENT_LABEL_BYTES;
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
    /// Where it works.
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
        "List open agents with their session handles (such as @s12), names and what they are doing. `waiting` means that one waits for a person to approve something. An idle one can have a question open: agent_read shows it.",
        json!({
            "type": "object",
            "properties": {
                "scope": {
                    "type": "string",
                    "enum": ["tree", "all"],
                    "description": "`tree`: who started you, and all that was started from there. `all`: also agents that are shared with everybody in the universe, if you may reach them. Default: tree."
                },
                "query": { "type": "string", "minLength": 1, "description": "Part of a name or session ID." },
                "after": { "type": "string", "description": "next_after of the previous page." }
            },
            "additionalProperties": false
        }),
    )
    .with_output_schema(output_schema_for::<AgentListOutput>())
}
