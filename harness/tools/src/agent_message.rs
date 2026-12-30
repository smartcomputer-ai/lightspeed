//! Passive notes from a native session to another one that it can see.

use crate::{
    ToolError, ToolResult, agents::MAX_SUBAGENT_INPUT_BYTES, definitions::output_schema_for,
    runtime::FunctionDefinition,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const AGENT_MESSAGE_TOOL_ID: &str = "agent.message";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentMessageArgs {
    pub to: String,
    pub text: String,
}

impl AgentMessageArgs {
    pub fn validate(&self) -> ToolResult<()> {
        if self.to != "parent"
            && !self.to.starts_with('@')
            && harness::SessionId::try_new(&self.to).is_err()
        {
            return Err(ToolError::InvalidRequest {
                message: "to must be `parent` or a session ID".into(),
            });
        }
        if self.text.trim().is_empty() || self.text.len() > MAX_SUBAGENT_INPUT_BYTES {
            return Err(ToolError::InvalidRequest {
                message: format!(
                    "text must be non-empty and at most {MAX_SUBAGENT_INPUT_BYTES} bytes"
                ),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessageDelivery {
    /// The native session reads the note at its next model step.
    NextModelStep,
    /// Queued for the external driver's next explicit prompt, subject to its input limit.
    NextPrompt,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct AgentMessageOutput {
    /// Session that recorded the message.
    pub session_id: String,
    /// When the recipient can see the recorded note.
    pub delivery: AgentMessageDelivery,
}

pub(crate) fn definition() -> FunctionDefinition {
    FunctionDefinition::new(
        "agent_message",
        "Leave a note for another agent. It starts no work and interrupts no wait. The other one reads it with its next step, an installed agent with its next work.",
        json!({
            "type": "object",
            "properties": {
                "to": { "type": "string", "minLength": 1, "description": "`parent`, a session handle from agent_list such as @s12, or a full session ID." },
                "text": { "type": "string", "minLength": 1, "description": "Note for the recipient." }
            },
            "required": ["to", "text"],
            "additionalProperties": false
        }),
    ).with_output_schema(output_schema_for::<AgentMessageOutput>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_recipient_and_bounds_message_text_by_bytes() {
        let args = |to: &str, text: &str| AgentMessageArgs {
            to: to.into(),
            text: text.into(),
        };
        assert!(args("parent", "Update").validate().is_ok());
        assert!(args("agent_child", "Update").validate().is_ok());
        assert!(args("", "Update").validate().is_err());
        assert!(args("parent", " \n ").validate().is_err());
        assert!(
            args("parent", &"é".repeat(MAX_SUBAGENT_INPUT_BYTES / 2 + 1))
                .validate()
                .is_err()
        );
    }
}
