//! Retiring a direct child session the parent no longer needs.

use crate::{ToolError, ToolResult, definitions::output_schema_for, runtime::FunctionDefinition};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const AGENT_CLOSE_TOOL_ID: &str = "subagent.close";
pub const AGENT_CLOSE_TOOL_NAME: &str = "agent_close";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCloseArgs {
    pub child_session_id: String,
}

impl AgentCloseArgs {
    pub fn validate(&self) -> ToolResult<harness::SessionId> {
        harness::SessionId::try_new(&self.child_session_id).map_err(|_| ToolError::InvalidRequest {
            message: "child_session_id must be the session ID of one of your direct children"
                .into(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct AgentCloseOutput {
    /// The closed child session.
    pub session_id: String,
}

pub(crate) fn definition() -> FunctionDefinition {
    FunctionDefinition::new(
        AGENT_CLOSE_TOOL_NAME,
        "Close one of your direct children once you no longer need it, together with its own children. Its conversation stays readable but it cannot take further assignments. A child with an outstanding assignment cannot be closed: await or cancel that assignment first. Closing an already closed child succeeds.",
        json!({
            "type": "object",
            "properties": {
                "child_session_id": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Session ID of your direct child to close."
                }
            },
            "required": ["child_session_id"],
            "additionalProperties": false
        }),
    )
    .with_output_schema(output_schema_for::<AgentCloseOutput>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_exactly_a_valid_child_session_id() {
        let args: AgentCloseArgs =
            serde_json::from_value(json!({ "child_session_id": "agent_child" })).expect("decode");
        assert_eq!(args.validate().expect("valid").as_str(), "agent_child");
        let blank: AgentCloseArgs =
            serde_json::from_value(json!({ "child_session_id": "" })).expect("decode");
        assert!(matches!(
            blank.validate(),
            Err(ToolError::InvalidRequest { .. })
        ));
        assert!(
            serde_json::from_value::<AgentCloseArgs>(
                json!({ "child_session_id": "agent_child", "force": true })
            )
            .is_err()
        );
        assert!(serde_json::from_value::<AgentCloseArgs>(json!({})).is_err());
    }

    #[test]
    fn definition_names_the_tool_and_requires_the_child() {
        let definition = definition();
        assert_eq!(definition.name.as_str(), AGENT_CLOSE_TOOL_NAME);
        assert_eq!(
            definition.input_schema["required"],
            json!(["child_session_id"])
        );
    }
}
