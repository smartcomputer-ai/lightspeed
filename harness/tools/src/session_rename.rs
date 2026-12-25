//! Renaming the calling session. The target is always the session that owns
//! the call: the tool accepts no session ID, so it cannot rename another
//! session, and the runtime records the name as chosen by an agent.

use crate::{ToolError, ToolResult, definitions::output_schema_for, runtime::FunctionDefinition};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const SESSION_RENAME_TOOL_ID: &str = "session.rename";
pub const SESSION_RENAME_TOOL_NAME: &str = "session_rename";
/// A session name shares the bound of a sub-agent label: both write the same
/// display name.
pub const MAX_SESSION_NAME_BYTES: usize = crate::subagents::MAX_SUBAGENT_LABEL_BYTES;

/// Validate a session display name chosen by an agent, whether a parent's
/// label for a child or a session naming itself. `field` names the argument
/// in the model-visible error.
pub fn validate_session_name(field: &str, name: &str) -> ToolResult<()> {
    if name.trim().is_empty() || name.len() > MAX_SESSION_NAME_BYTES {
        return Err(ToolError::InvalidRequest {
            message: format!(
                "{field} must be non-empty and at most {MAX_SESSION_NAME_BYTES} bytes"
            ),
        });
    }
    // The name is stored in a text column that cannot hold NUL.
    if name.contains('\0') {
        return Err(ToolError::InvalidRequest {
            message: format!("{field} cannot contain a NUL character"),
        });
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRenameArgs {
    pub name: String,
}

impl SessionRenameArgs {
    pub fn validate(&self) -> ToolResult<&str> {
        validate_session_name("name", &self.name)?;
        Ok(&self.name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct SessionRenameOutput {
    /// This session's display name after the rename.
    pub name: String,
    /// Who chose the current name: `agent` after a self-rename.
    pub source: String,
}

pub(crate) fn definition() -> FunctionDefinition {
    FunctionDefinition::new(
        SESSION_RENAME_TOOL_NAME,
        "Give this session a short, descriptive name. If it has no name, set one once its purpose is clear. Keep a user-assigned name unless there is a compelling reason to change it. The session ID and conversation stay the same.",
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": format!("New display name for this session, at most {MAX_SESSION_NAME_BYTES} bytes.")
                }
            },
            "required": ["name"],
            "additionalProperties": false
        }),
    )
    .with_output_schema(output_schema_for::<SessionRenameOutput>())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(value: serde_json::Value) -> serde_json::Result<SessionRenameArgs> {
        serde_json::from_value(value)
    }

    #[test]
    fn accepts_only_a_name_and_never_a_target_session() {
        let args = decode(json!({ "name": "Release review" })).expect("decode");
        assert_eq!(args.validate().expect("valid"), "Release review");
        for extra in [
            json!({ "name": "x", "session_id": "agent_42" }),
            json!({ "name": "x", "child_session_id": "agent_42" }),
            json!({ "name": "x", "source": "user" }),
        ] {
            assert!(decode(extra).is_err());
        }
        assert!(decode(json!({})).is_err());
    }

    #[test]
    fn applies_the_sub_agent_label_rules() {
        for invalid in [
            String::new(),
            "   ".to_owned(),
            "a\0b".to_owned(),
            "x".repeat(MAX_SESSION_NAME_BYTES + 1),
        ] {
            let args = decode(json!({ "name": invalid })).expect("decode");
            assert!(matches!(
                args.validate(),
                Err(ToolError::InvalidRequest { .. })
            ));
        }
        let longest = "x".repeat(MAX_SESSION_NAME_BYTES);
        let args = decode(json!({ "name": longest })).expect("decode");
        args.validate().expect("the bound is inclusive");
    }

    #[test]
    fn definition_requires_only_the_name() {
        let definition = definition();
        assert_eq!(definition.name.as_str(), SESSION_RENAME_TOOL_NAME);
        assert_eq!(definition.input_schema["required"], json!(["name"]));
        assert_eq!(
            definition.input_schema["properties"]
                .as_object()
                .expect("properties")
                .keys()
                .collect::<Vec<_>>(),
            ["name"]
        );
    }
}
