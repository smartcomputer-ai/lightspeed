//! Live universe-environment discovery and session selection tool contracts.

use environment_protocol::data::{
    handshake::{FilesystemCapabilities, InitializeResponse, JobCapabilities, ProcessCapabilities},
    platform::PlatformFacts,
};
use harness::ToolId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::ToolResult;

pub const ENVIRONMENT_LIST_TOOL_NAME: &str = "environment_list";
pub const ENVIRONMENT_READ_TOOL_NAME: &str = "environment_read";
pub const ENVIRONMENT_ACTIVATE_TOOL_NAME: &str = "environment_activate";
pub const ENVIRONMENT_DEACTIVATE_TOOL_NAME: &str = "environment_deactivate";

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentListArgs {}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct EnvironmentReadArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct EnvironmentActivateArgs {
    pub environment_id: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentDeactivateArgs {}

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EnvironmentModelView {
    pub environment_id: String,
    pub display_name: Option<String>,
    pub status: Option<String>,
    pub access: String,
    pub default: bool,
    pub working_directory: Option<String>,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
}

#[derive(Clone, Debug, Serialize, schemars::JsonSchema)]
pub struct EnvironmentReadOutput {
    #[serde(flatten)]
    pub environment: EnvironmentModelView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<PlatformFacts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<EnvironmentExecutionCapabilities>,
}

/// The daemon's execution support. The session's access is reported separately.
#[derive(Clone, Debug, Serialize, schemars::JsonSchema)]
pub struct EnvironmentExecutionCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<FilesystemCapabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process: Option<ProcessCapabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<JobCapabilities>,
}

impl EnvironmentReadOutput {
    pub fn new(environment: EnvironmentModelView, observed: Option<InitializeResponse>) -> Self {
        let mut output = Self {
            environment,
            platform: None,
            home_directory: None,
            capabilities: None,
        };
        if let Some(observed) = observed {
            output
                .environment
                .working_directory
                .get_or_insert_with(|| observed.default_cwd.to_native());
            output.platform = Some(observed.platform);
            output.home_directory = observed.home_directory.map(|home| home.to_native());
            output.capabilities = Some(EnvironmentExecutionCapabilities {
                filesystem: observed.capabilities.filesystem,
                process: observed.capabilities.process,
                job: observed.capabilities.job,
            });
        }
        output
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EnvironmentListOutput {
    pub environments: Vec<EnvironmentModelView>,
}

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EnvironmentActivateOutput {
    pub environment_id: String,
    pub active: bool,
    pub ready: bool,
    pub status: String,
    pub access: String,
    pub working_directory: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EnvironmentDeactivateOutput {
    pub active: bool,
}

pub fn is_environment_control_tool(tool_id: &ToolId) -> bool {
    matches!(
        tool_id.as_str(),
        "environment.list" | "environment.read" | "environment.activate" | "environment.deactivate"
    )
}

pub fn is_environment_selection_tool(tool_id: &ToolId) -> bool {
    matches!(
        tool_id.as_str(),
        "environment.activate" | "environment.deactivate"
    )
}

pub fn environment_control_tool_definitions(
    selection: bool,
) -> ToolResult<Vec<crate::runtime::FunctionDefinition>> {
    let mut tools = vec![(
        ENVIRONMENT_READ_TOOL_NAME,
        "Read an attached environment's status, access, working directory, and reported platform and execution capabilities. Call this before composing a platform-specific command when you need the OS, shell, or path convention. Omit environment_id for the active environment, or pass an attached environment reference. This lookup does not wake a stopped machine.",
        optional_environment_id_schema(),
    )];
    if selection {
        tools.extend([
            (
                ENVIRONMENT_LIST_TOOL_NAME,
                "List the environments attached to this session with their status, this session's access on each, and which one is active.",
                empty_schema(),
            ),
            (
                ENVIRONMENT_ACTIVATE_TOOL_NAME,
                "Select one attached environment as this session's active environment using its short handle or full ID. The tool surface does not change; calls outside the active environment's access are rejected. Environment-dependent tools must be called in a later turn.",
                required_environment_id_schema(),
            ),
            (
                ENVIRONMENT_DEACTIVATE_TOOL_NAME,
                "Clear this session's active environment without closing or changing the universe environment.",
                empty_schema(),
            ),
        ]);
    }
    tools
        .into_iter()
        .map(|(name, description, schema)| function_definition(name, description, schema))
        .collect()
}

fn function_definition(
    name: &'static str,
    description: &'static str,
    schema: Value,
) -> ToolResult<crate::runtime::FunctionDefinition> {
    let output_schema = match name {
        ENVIRONMENT_READ_TOOL_NAME => {
            crate::definitions::output_schema_for::<EnvironmentReadOutput>()
        }
        ENVIRONMENT_LIST_TOOL_NAME => {
            crate::definitions::output_schema_for::<EnvironmentListOutput>()
        }
        ENVIRONMENT_ACTIVATE_TOOL_NAME => {
            crate::definitions::output_schema_for::<EnvironmentActivateOutput>()
        }
        ENVIRONMENT_DEACTIVATE_TOOL_NAME => {
            crate::definitions::output_schema_for::<EnvironmentDeactivateOutput>()
        }
        _ => unreachable!("owned environment control tool"),
    };
    Ok(
        crate::runtime::FunctionDefinition::new(name, description, schema)
            .with_output_schema(output_schema),
    )
}

fn optional_environment_id_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "environment_id": { "type": ["string", "null"], "minLength": 1 }
        },
        "additionalProperties": false
    })
}

fn required_environment_id_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "environment_id": { "type": "string", "minLength": 1 }
        },
        "required": ["environment_id"],
        "additionalProperties": false
    })
}

fn empty_schema() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_surface_separates_always_on_read_from_selection_tools() {
        let read_only = environment_control_tool_definitions(false).expect("read tool bundle");
        assert_eq!(read_only.len(), 1);
        assert_eq!(read_only[0].name.as_str(), ENVIRONMENT_READ_TOOL_NAME);

        let bundles = environment_control_tool_definitions(true).expect("control tool bundles");
        assert_eq!(
            bundles
                .iter()
                .map(|bundle| bundle.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                ENVIRONMENT_READ_TOOL_NAME,
                ENVIRONMENT_LIST_TOOL_NAME,
                ENVIRONMENT_ACTIVATE_TOOL_NAME,
                ENVIRONMENT_DEACTIVATE_TOOL_NAME,
            ]
        );
    }

    #[test]
    fn read_arguments_default_to_the_active_environment() {
        let args: EnvironmentReadArgs = serde_json::from_value(json!({})).expect("read args");
        assert_eq!(args.environment_id, None);
        let explicit: EnvironmentReadArgs =
            serde_json::from_value(json!({ "environment_id": "environment_1" }))
                .expect("explicit read args");
        assert_eq!(explicit.environment_id.as_deref(), Some("environment_1"));
    }

    #[test]
    fn read_reports_machine_facts_and_keeps_the_attachment_directory() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../environments/environment-protocol/fixtures/data/initialize.json"
        ))
        .unwrap();
        let observed: InitializeResponse =
            serde_json::from_value(fixture["response"].clone()).unwrap();
        let view = EnvironmentModelView {
            environment_id: "devbox".into(),
            display_name: None,
            status: Some("ready".into()),
            access: "exec".into(),
            default: false,
            working_directory: None,
            active: true,
            status_message: None,
        };
        let default_directory = observed.default_cwd.to_native();
        let mut configured = view.clone();
        configured.working_directory = Some("/project".into());
        for (view, directory) in [(view, default_directory.as_str()), (configured, "/project")] {
            let output =
                serde_json::to_value(EnvironmentReadOutput::new(view, Some(observed.clone())))
                    .unwrap();
            let definition = environment_control_tool_definitions(false)
                .unwrap()
                .remove(0);
            jsonschema::validator_for(&definition.output_schema.unwrap())
                .unwrap()
                .validate(&output)
                .expect("environment_read output matches its advertised schema");
            assert_eq!(output["environment_id"], "devbox");
            assert_eq!(output["working_directory"], directory);
            assert_eq!(output["platform"]["os"], "linux");
            assert_eq!(output["platform"]["pathConvention"], "posix");
            assert_eq!(output["platform"]["defaultShell"], "bash");
            assert_eq!(output["platform"]["shells"][0]["executable"], "/bin/bash");
            assert_eq!(output["capabilities"]["process"]["pty"], true);
            assert_eq!(output["capabilities"]["filesystem"]["transfer"], true);
            assert!(output["capabilities"].get("agent").is_none());
        }
    }

    #[test]
    fn selection_classification_excludes_discovery_tools() {
        assert!(!is_environment_selection_tool(&ToolId::new(
            "environment.list",
        )));
        assert!(!is_environment_selection_tool(&ToolId::new(
            "environment.read",
        )));
        assert!(is_environment_selection_tool(&ToolId::new(
            "environment.activate",
        )));
        assert!(is_environment_selection_tool(&ToolId::new(
            "environment.deactivate",
        )));
    }
}
