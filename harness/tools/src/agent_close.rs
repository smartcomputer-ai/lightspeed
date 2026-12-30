//! Retiring a direct child session the parent no longer needs.

use crate::{ToolError, ToolResult, definitions::output_schema_for, runtime::FunctionDefinition};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const AGENT_CLOSE_TOOL_ID: &str = "agent.close";
pub const AGENT_CLOSE_TOOL_NAME: &str = "agent_close";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCloseArgs {
    pub session_id: String,
}

impl AgentCloseArgs {
    pub fn validate(&self) -> ToolResult<harness::SessionId> {
        harness::SessionId::try_new(&self.session_id).map_err(|_| ToolError::InvalidRequest {
            message: "session_id must be the ID of one of your children".into(),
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
        "Close one of your children and all that it has started. Await or cancel its open work first. A closed conversation can still be read, but gets no more work.",
        json!({
            "type": "object",
            "properties": {
                "session_id": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Session handle such as @s12 or full ID of the child."
                }
            },
            "required": ["session_id"],
            "additionalProperties": false
        }),
    )
    .with_output_schema(output_schema_for::<AgentCloseOutput>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_exactly_a_valid_session_id() {
        let args: AgentCloseArgs =
            serde_json::from_value(json!({ "session_id": "agent_child" })).expect("decode");
        assert_eq!(args.validate().expect("valid").as_str(), "agent_child");
        let blank: AgentCloseArgs =
            serde_json::from_value(json!({ "session_id": "" })).expect("decode");
        assert!(matches!(
            blank.validate(),
            Err(ToolError::InvalidRequest { .. })
        ));
        assert!(
            serde_json::from_value::<AgentCloseArgs>(
                json!({ "session_id": "agent_child", "force": true })
            )
            .is_err()
        );
        assert!(serde_json::from_value::<AgentCloseArgs>(json!({})).is_err());
    }

    #[test]
    fn definition_names_the_tool_and_requires_the_child() {
        let definition = definition();
        assert_eq!(definition.name.as_str(), AGENT_CLOSE_TOOL_NAME);
        assert_eq!(definition.input_schema["required"], json!(["session_id"]));
    }
}
