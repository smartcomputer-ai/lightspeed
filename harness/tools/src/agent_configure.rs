//! Another configuration for the calling session or one of its children.
use crate::{
    ToolError, ToolResult,
    agents::{CONFIG_DESCRIPTION, EnvironmentArgs},
    definitions::output_schema_for,
    runtime::FunctionDefinition,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const AGENT_CONFIGURE_TOOL_ID: &str = "agent.configure";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfigureArgs {
    pub session_id: String,
    pub config_revision: Option<u64>,
    pub profile: Option<String>,
    pub config: Option<Value>,
    pub options: Option<std::collections::BTreeMap<String, Value>>,
    pub environment: Option<EnvironmentArgs>,
}

impl AgentConfigureArgs {
    pub fn validate(&self) -> ToolResult<()> {
        crate::agent_read::target(&self.session_id)?;
        match (&self.profile, &self.config, &self.options) {
            (Some(profile), None, None) if !profile.trim().is_empty() => {}
            (None, Some(config), None) if config.is_object() => {}
            (None, None, Some(_)) => {
                if self.environment.is_some() {
                    return Err(invalid("an installed agent stays on its environment"));
                }
                return Ok(());
            }
            _ => {
                return Err(invalid(
                    "choose exactly one of profile, config (an object) or options",
                ));
            }
        }
        self.environment
            .as_ref()
            .map_or(Ok(()), EnvironmentArgs::validate)
    }
}

fn invalid(message: &str) -> ToolError {
    ToolError::InvalidRequest {
        message: message.to_owned(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct AgentConfigureOutput {
    pub session_id: String,
    /// The new revision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_revision: Option<u64>,
    /// When the change applies.
    pub applies: String,
}

pub(crate) fn definition() -> FunctionDefinition {
    FunctionDefinition::new(
        "agent_configure",
        "Supply session_id and exactly one of profile, config or options. For yourself or a native child, profile or config replaces the entire configuration on the next run. The model provider and API kind stay fixed. For an idle installed child, supply options to change only the specified settings immediately.",
        json!({
            "type": "object",
            "properties": {
                "session_id": { "type": "string", "minLength": 1, "description": "`self`, or a child’s session handle such as @s12 or full ID." },
                "config_revision": { "type": "integer", "minimum": 0, "description": "Optional. Pass the config_revision from agent_read to reject the change if someone has edited the configuration since." },
                "profile": { "type": "string", "description": "ID of a profile to use as the replacement configuration." },
                "config": { "type": "object", "description": CONFIG_DESCRIPTION },
                "options": { "type": "object", "description": "For an idle installed agent, specify the options to change by ID. Omitted options keep their current values." },
                "environment": EnvironmentArgs::schema("Where the native agent works on its next run. With a custom config, setting environment requires config.environmentUse. Omit environment to keep the current machine if the new configuration uses one.")
            },
            "required": ["session_id"],
            "additionalProperties": false
        }),
    )
    .with_output_schema(output_schema_for::<AgentConfigureOutput>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_chooses_one_source_and_may_guard_against_concurrent_edits() {
        let valid = |value| {
            serde_json::from_value::<AgentConfigureArgs>(value)
                .is_ok_and(|args| args.validate().is_ok())
        };
        for args in [
            json!({"session_id": "self", "profile": "coder"}),
            json!({"session_id": "child-1", "config": {"instructions": "Review."}}),
            json!({"session_id": "self", "config_revision": 1, "profile": "coder"}),
            json!({"session_id": "child-1", "config_revision": 2, "config": {}, "environment": {"directory": "shop"}}),
            json!({"session_id": "child-1", "options": {"model": "fast"}}),
        ] {
            assert!(valid(args));
        }
        for args in [
            json!({"session_id": "self"}),
            json!({"session_id": "self", "config_revision": 1}),
            json!({"session_id": "self", "config_revision": 1, "profile": "coder", "config": {}}),
            json!({"session_id": "self", "config_revision": 1, "config": "coder"}),
            json!({"session_id": "child-1", "options": {}, "environment": {"directory": "shop"}}),
        ] {
            assert!(!valid(args));
        }
    }
}
