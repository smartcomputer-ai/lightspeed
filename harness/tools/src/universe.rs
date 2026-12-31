//! Finding what the universe has.
use crate::{
    ToolError, ToolResult, definitions::output_schema_for, model_call::ModelOperation,
    runtime::FunctionDefinition,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const UNIVERSE_LIST_TOOL_ID: &str = "universe.list";
pub const UNIVERSE_READ_TOOL_ID: &str = "universe.read";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UniverseKind {
    Environment,
    Profile,
    McpServer,
    Workspace,
    Model,
}

const KINDS: [&str; 5] = ["environment", "profile", "mcp_server", "workspace", "model"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UniverseListArgs {
    pub kind: UniverseKind,
    /// Models that can be called for it, instead of those that run agents.
    pub operation: Option<ModelOperation>,
    pub query: Option<String>,
    pub after: Option<String>,
}

impl UniverseListArgs {
    pub fn validate(&self) -> ToolResult<()> {
        if self.operation.is_some() && self.kind != UniverseKind::Model {
            return Err(ToolError::InvalidRequest {
                message: "operation is only for models: leave it out, or set kind to model"
                    .to_owned(),
            });
        }
        crate::agent_list::validate_query(self.query.as_deref())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UniverseReadArgs {
    pub kind: UniverseKind,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct UniverseEntry {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What else matters for choosing it, such as whether an environment is ready.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct UniverseListOutput {
    pub entries: Vec<UniverseEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_after: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub struct UniverseReadOutput {
    pub kind: UniverseKind,
    pub id: String,
    pub value: Value,
}

pub(crate) fn list_definition() -> FunctionDefinition {
    FunctionDefinition::new(
        "universe_list",
        "Find what you can use for yourself and the agents that you start: environments (machines), profiles, MCP servers, workspaces and models. Environment and workspace handles such as @e2 and @w3 work across sessions in this universe.",
        json!({
            "type": "object",
            "properties": {
                "kind": { "type": "string", "enum": KINDS },
                "operation": { "type": "string", "enum": ModelOperation::ALL.map(ModelOperation::as_str), "description": "Only with kind model: the models that you can ask with model_call for this operation. Without it, models that can run an agent." },
                "query": { "type": "string", "minLength": 1, "description": "Part of an ID, name or description." },
                "after": { "type": "string", "description": "next_after of the previous page." }
            },
            "required": ["kind"],
            "additionalProperties": false
        }),
    )
    .with_output_schema(output_schema_for::<UniverseListOutput>())
}

pub(crate) fn read_definition() -> FunctionDefinition {
    FunctionDefinition::new(
        "universe_read",
        "Show one entry of universe_list in full. For a profile, adapt value.config and pass it as config to agent_start or agent_configure. For a model that you can ask with model_call, value has the schemas of input and options and an example.",
        json!({
            "type": "object",
            "properties": {
                "kind": { "type": "string", "enum": KINDS },
                "id": { "type": "string", "minLength": 1, "description": "Handle from universe_list or full ID." }
            },
            "required": ["kind", "id"],
            "additionalProperties": false
        }),
    )
    .with_output_schema(output_schema_for::<UniverseReadOutput>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_offers_every_kind() {
        for kind in KINDS {
            serde_json::from_value::<UniverseKind>(json!(kind)).unwrap();
        }
        assert!(serde_json::from_value::<UniverseListArgs>(json!({"kind": "secret"})).is_err());
    }

    #[test]
    fn an_operation_is_only_for_models() {
        let validate = |kind: &str| {
            serde_json::from_value::<UniverseListArgs>(
                json!({ "kind": kind, "operation": "decide" }),
            )
            .unwrap()
            .validate()
        };
        validate("model").unwrap();
        assert!(matches!(
            validate("profile"),
            Err(ToolError::InvalidRequest { .. })
        ));
    }
}
