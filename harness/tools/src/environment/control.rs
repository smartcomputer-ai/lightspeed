//! The tool that reads the live state of the session's machine.

use environment_protocol::data::{
    handshake::{FilesystemCapabilities, InitializeResponse, ProcessCapabilities},
    platform::PlatformFacts,
};
use harness::ToolId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{error::ToolResult, runtime::FunctionDefinition};

pub const ENVIRONMENT_READ_TOOL_NAME: &str = "environment_read";

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct EnvironmentReadArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EnvironmentModelView {
    pub environment_id: String,
    pub display_name: Option<String>,
    pub status: Option<String>,
    pub access: String,
    pub working_directory: Option<String>,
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
    /// The folders of the machine that are connected to a workspace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connected_folders: Vec<ConnectedFolder>,
    /// The answer for the `path` of the call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathAnswer>,
}

/// A folder that is kept the same as a workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct ConnectedFolder {
    pub path: String,
    /// The id of the workspace.
    pub workspace: String,
    /// `editable` or `read-only`.
    pub access: String,
    pub state: String,
    /// Why it is not up to date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<String>,
    /// Not saved in the workspace. What may be lost comes first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only_on_this_machine: Vec<UnsavedFiles>,
    /// What the machine could not write or change as the workspace has it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_written_here: Vec<UnwrittenFile>,
    /// Files whose version from this machine did not count, during the last day.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaced: Vec<ReplacedFile>,
    /// How many more there are in these lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_listed: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct UnsavedFiles {
    /// A file, or a folder with everything in it that has this reason.
    pub path: String,
    /// How many files.
    pub files: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct UnwrittenFile {
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct ReplacedFile {
    pub path: String,
    pub at: String,
    pub reason: String,
    /// The revision that has the version from this machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct PathAnswer {
    pub path: String,
    /// The path of the connected folder that it is in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connected_folder: Option<String>,
    /// Whether it is saved.
    pub answer: String,
}

/// The daemon's execution support. The session's access is reported separately.
#[derive(Clone, Debug, Serialize, schemars::JsonSchema)]
pub struct EnvironmentExecutionCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<FilesystemCapabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process: Option<ProcessCapabilities>,
}

impl EnvironmentReadOutput {
    pub fn new(environment: EnvironmentModelView, observed: Option<InitializeResponse>) -> Self {
        let mut output = Self {
            environment,
            platform: None,
            home_directory: None,
            capabilities: None,
            connected_folders: Vec::new(),
            path: None,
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
            });
        }
        output
    }
}

pub fn is_environment_control_tool(tool_id: &ToolId) -> bool {
    tool_id.as_str() == "environment.read"
}

pub fn environment_control_tool_definitions() -> ToolResult<Vec<FunctionDefinition>> {
    Ok(vec![
        FunctionDefinition::new(
            ENVIRONMENT_READ_TOOL_NAME,
            "Read the status of this session's machine, its access, working directory, and reported platform and execution capabilities. Call this before composing a platform-specific command when you need the OS, shell, or path convention. It also has the state of connected folders: what is not saved, and which files were replaced. With path, it says whether that path is in such a folder and will be saved. This lookup does not wake a stopped machine.",
            read_schema(),
        )
        .with_output_schema(crate::definitions::output_schema_for::<EnvironmentReadOutput>()),
    ])
}

fn read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": ["string", "null"],
                "minLength": 1,
                "description": "Absolute, or relative to the working directory."
            }
        },
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_is_always_about_the_machine_of_the_session() {
        serde_json::from_value::<EnvironmentReadArgs>(json!({})).expect("read args");
        assert!(
            serde_json::from_value::<EnvironmentReadArgs>(json!({ "environment_id": "other" }))
                .is_err()
        );
    }

    #[test]
    fn read_reports_machine_facts_and_keeps_the_directory_of_the_session() {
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
            working_directory: None,
            status_message: None,
        };
        let default_directory = observed.default_cwd.to_native();
        let mut configured = view.clone();
        configured.working_directory = Some("/project".into());
        for (view, directory) in [(view, default_directory.as_str()), (configured, "/project")] {
            let output =
                serde_json::to_value(EnvironmentReadOutput::new(view, Some(observed.clone())))
                    .unwrap();
            let definition = environment_control_tool_definitions().unwrap().remove(0);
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
            assert_eq!(output["capabilities"]["filesystem"]["write"], true);
            for hidden in ["agent", "server"] {
                assert!(output["capabilities"].get(hidden).is_none(), "{hidden}");
            }
        }
    }

    #[test]
    fn connected_folders_match_the_schema_and_are_left_out_without_any() {
        let view = EnvironmentModelView {
            environment_id: "devbox".into(),
            display_name: None,
            status: None,
            access: "read".into(),
            working_directory: None,
            status_message: None,
        };
        let schema = environment_control_tool_definitions()
            .unwrap()
            .remove(0)
            .output_schema
            .unwrap();
        let schema = jsonschema::validator_for(&schema).unwrap();
        let mut output = EnvironmentReadOutput::new(view, None);
        let without = serde_json::to_value(&output).unwrap();
        assert!(without.get("connected_folders").is_none() && without.get("path").is_none());
        schema.validate(&without).unwrap();
        output.connected_folders = vec![ConnectedFolder {
            path: "/work/library".into(),
            workspace: "library".into(),
            access: "editable".into(),
            state: "up to date".into(),
            ..Default::default()
        }];
        output.path = Some(PathAnswer {
            path: "/work/library/a".into(),
            connected_folder: Some("/work/library".into()),
            answer: "Saved.".into(),
        });
        let with = serde_json::to_value(&output).unwrap();
        schema.validate(&with).unwrap();
        assert_eq!(with["connected_folders"][0].as_object().unwrap().len(), 4);
    }
}
