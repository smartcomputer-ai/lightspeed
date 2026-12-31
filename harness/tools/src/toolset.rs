//! Provider-independent session tool registration.

use std::collections::BTreeMap;

use harness::{ProviderApiKind, ToolId, ToolSpec, WorkflowToolBinding};

use crate::{
    builtin::{BuiltinTool, BuiltinToolDomain, BuiltinToolOperation, BuiltinToolSurface},
    concurrency::ConcurrencyToolsetConfig,
    definitions::{BuiltinSettings, register},
    error::{ToolError, ToolResult},
    runtime::ToolTarget,
    web::search::WebSearchToolConfig,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolsetConfig {
    pub builtin: BuiltinToolsetConfig,
    pub web: WebToolsetConfig,
    pub concurrency: ConcurrencyToolsetConfig,
    pub agent_message: bool,
    /// `ask_user`, for sessions that someone can answer.
    pub ask_user: bool,
    /// Closing a direct child follows the delegation grant itself.
    pub agent_close: bool,
    /// `agent_rename` and `agent_read`. Every native session can rename and read itself.
    pub agent_self: bool,
    pub agent_configure: bool,
    pub universe: bool,
    pub environment_read: bool,
    /// `model_call`, and the tools that find the models for it.
    pub model_call: bool,
    /// Scripts store contents of their own and publish them. Elsewhere, the file tools
    /// do that, and only `blob_read` is offered.
    pub code_mode: bool,
}

impl ToolsetConfig {
    pub fn empty() -> Self {
        Self {
            builtin: BuiltinToolsetConfig::disabled(),
            web: WebToolsetConfig::default(),
            concurrency: ConcurrencyToolsetConfig::default(),
            agent_message: false,
            ask_user: false,
            agent_close: false,
            agent_self: false,
            agent_configure: false,
            universe: false,
            environment_read: false,
            model_call: false,
            code_mode: false,
        }
    }

    pub fn workspace() -> Self {
        Self {
            builtin: BuiltinToolsetConfig::workspace(),
            ..Self::empty()
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WebToolsetConfig {
    pub search: Option<WebSearchToolConfig>,
    pub fetch: bool,
}

impl Default for ToolsetConfig {
    fn default() -> Self {
        Self::empty()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltinToolsetConfig {
    pub presentation: BuiltinToolPresentation,
    pub vfs: FilesystemToolsetConfig,
    pub environment: EnvironmentToolsetConfig,
}

impl BuiltinToolsetConfig {
    pub fn disabled() -> Self {
        Self {
            presentation: BuiltinToolPresentation::ProviderDefault,
            vfs: FilesystemToolsetConfig::disabled(),
            environment: EnvironmentToolsetConfig::disabled(),
        }
    }

    pub fn workspace() -> Self {
        Self {
            vfs: FilesystemToolsetConfig::workspace_edit(),
            ..Self::disabled()
        }
    }

    pub fn from_operations(operations: impl IntoIterator<Item = BuiltinToolOperation>) -> Self {
        let mut config = Self::disabled();
        for operation in operations {
            config.enable_operation(operation);
        }
        config
    }

    pub fn vfs_from_operations(
        operations: impl IntoIterator<Item = BuiltinToolOperation>,
    ) -> ToolResult<Self> {
        let mut config = Self::disabled();
        for operation in operations {
            match operation {
                BuiltinToolOperation::ReadFile | BuiltinToolOperation::Reference => {
                    config.vfs.read_file = true
                }
                BuiltinToolOperation::WriteFile => config.vfs.write_file = true,
                BuiltinToolOperation::EditFile => config.vfs.edit_file = true,
                BuiltinToolOperation::ApplyPatch => config.vfs.apply_patch = true,
                BuiltinToolOperation::Grep => config.vfs.grep = true,
                BuiltinToolOperation::Glob => config.vfs.glob = true,
                BuiltinToolOperation::ListDir => config.vfs.list_dir = true,
                BuiltinToolOperation::RunProcess | BuiltinToolOperation::ContinueProcess => {
                    return Err(ToolError::InvalidRequest {
                        message: "non-filesystem operation cannot be enabled in the VFS domain"
                            .to_owned(),
                    });
                }
            }
        }
        Ok(config)
    }

    pub fn enable_operation(&mut self, operation: BuiltinToolOperation) {
        match operation {
            BuiltinToolOperation::Reference => self.vfs.read_file = true,
            BuiltinToolOperation::ReadFile => self.environment.filesystem.read_file = true,
            BuiltinToolOperation::WriteFile => self.environment.filesystem.write_file = true,
            BuiltinToolOperation::EditFile => self.environment.filesystem.edit_file = true,
            BuiltinToolOperation::ApplyPatch => self.environment.filesystem.apply_patch = true,
            BuiltinToolOperation::Grep => self.environment.filesystem.grep = true,
            BuiltinToolOperation::Glob => self.environment.filesystem.glob = true,
            BuiltinToolOperation::ListDir => self.environment.filesystem.list_dir = true,
            BuiltinToolOperation::RunProcess => self.environment.run_process = true,
            BuiltinToolOperation::ContinueProcess => self.environment.continue_process = true,
        }
    }

    pub fn enabled(&self) -> bool {
        self.vfs.enabled() || self.environment.enabled()
    }

    /// None with a machine: the file tools have the same names there, and a path can
    /// mean only one place. A configuration never has both.
    fn vfs_operations(&self) -> Vec<BuiltinToolOperation> {
        if self.environment.filesystem.enabled() {
            return Vec::new();
        }
        let mut operations = self.vfs.operations();
        if self.vfs.read_file {
            operations.push(BuiltinToolOperation::Reference);
        }
        operations
    }
}

impl Default for BuiltinToolsetConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinToolPresentation {
    #[default]
    ProviderDefault,
    Canonical,
    CodexLike,
    ClaudeCodeLike,
}

impl BuiltinToolPresentation {
    pub(crate) fn prefers_patches(self, target: &ToolTarget) -> bool {
        self == Self::CodexLike
            || (self == Self::ProviderDefault
                && target.api_kind == ProviderApiKind::OpenAiResponses)
    }

    /// Responses and Completions share neutral filesystem tools and shell
    /// command execution. The resolver omits patch tools from the generic
    /// Completions default. Explicit Codex-like presentation prefers patches;
    /// Canonical keeps both patching and exact replacement available.
    pub(crate) fn surface(self, target: &ToolTarget) -> BuiltinToolSurface {
        match self {
            Self::ProviderDefault => match target.api_kind {
                ProviderApiKind::AnthropicMessages => BuiltinToolSurface::ClaudeCodeLike,
                ProviderApiKind::OpenAiResponses | ProviderApiKind::OpenAiCompletions => {
                    BuiltinToolSurface::CodexLike
                }
            },
            Self::Canonical => BuiltinToolSurface::Canonical,
            Self::CodexLike => BuiltinToolSurface::CodexLike,
            Self::ClaudeCodeLike => BuiltinToolSurface::ClaudeCodeLike,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FilesystemToolsetConfig {
    pub read_file: bool,
    pub write_file: bool,
    pub edit_file: bool,
    pub apply_patch: bool,
    pub grep: bool,
    pub glob: bool,
    pub list_dir: bool,
}

impl FilesystemToolsetConfig {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn read_only() -> Self {
        Self {
            read_file: true,
            grep: true,
            glob: true,
            list_dir: true,
            ..Self::disabled()
        }
    }

    pub fn workspace_edit() -> Self {
        Self {
            write_file: true,
            edit_file: true,
            apply_patch: true,
            ..Self::read_only()
        }
    }

    pub fn enabled(&self) -> bool {
        self.read_file
            || self.write_file
            || self.edit_file
            || self.apply_patch
            || self.grep
            || self.glob
            || self.list_dir
    }

    fn operations(&self) -> Vec<BuiltinToolOperation> {
        let mut operations = Vec::new();
        if self.read_file {
            operations.push(BuiltinToolOperation::ReadFile);
        }
        if self.write_file {
            operations.push(BuiltinToolOperation::WriteFile);
        }
        if self.edit_file {
            operations.push(BuiltinToolOperation::EditFile);
        }
        if self.apply_patch {
            operations.push(BuiltinToolOperation::ApplyPatch);
        }
        if self.grep {
            operations.push(BuiltinToolOperation::Grep);
        }
        if self.glob {
            operations.push(BuiltinToolOperation::Glob);
        }
        if self.list_dir {
            operations.push(BuiltinToolOperation::ListDir);
        }
        operations
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EnvironmentToolsetConfig {
    pub filesystem: FilesystemToolsetConfig,
    pub run_process: bool,
    /// The handle path. When off, every surface renders its one-shot
    /// process shape: the run tool waits to exit and no continue tool exists.
    pub continue_process: bool,
}

impl EnvironmentToolsetConfig {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn basic() -> Self {
        Self {
            filesystem: FilesystemToolsetConfig::workspace_edit(),
            run_process: true,
            continue_process: true,
        }
    }

    pub fn enabled(&self) -> bool {
        self.filesystem.enabled() || self.run_process || self.continue_process
    }

    /// Commands that may still be running when their call returns.
    fn leaves_commands_running(&self) -> bool {
        self.run_process && self.continue_process
    }

    fn operations(&self) -> Vec<BuiltinToolOperation> {
        let mut operations = self.filesystem.operations();
        if self.filesystem.read_file {
            operations.push(BuiltinToolOperation::Reference);
        }
        if self.run_process {
            operations.push(BuiltinToolOperation::RunProcess);
        }
        if self.run_process && self.continue_process {
            operations.push(BuiltinToolOperation::ContinueProcess);
        }
        operations
    }
}

/// Admitted logical registrations. Provider presentation is resolved per turn.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RegisteredToolset {
    pub tools: BTreeMap<ToolId, ToolSpec>,
}

/// Explicit-Promise workflow tools create model-owned completion promises, so their
/// admission pulls concurrency tools into the model toolset. Joined tools use
/// runtime-owned Promises and must not grant await/cancel/detach.
pub fn enable_concurrency_for_workflow_tools<'a>(
    config: &mut ToolsetConfig,
    bindings: impl IntoIterator<Item = &'a WorkflowToolBinding>,
) {
    if bindings
        .into_iter()
        .any(|binding| binding.completion.exposes_model_owned_promises())
    {
        config.concurrency.enabled = true;
    }
}

/// Merge trusted, already-admitted workflow definitions into the registry.
pub fn register_workflow_tools<'a>(
    toolset: &mut RegisteredToolset,
    bindings: impl IntoIterator<Item = &'a WorkflowToolBinding>,
) -> ToolResult<()> {
    for binding in bindings {
        binding
            .validate()
            .map_err(|error| ToolError::InvalidRequest {
                message: format!(
                    "invalid workflow tool {} binding: {error}",
                    binding.definition.workflow_tool_id
                ),
            })?;
        let tool_name = binding.definition.tool.id.clone();
        if toolset.tools.contains_key(&tool_name) {
            return Err(ToolError::InvalidRequest {
                message: format!(
                    "workflow tool {} tool name {} collides with another effective tool",
                    binding.definition.workflow_tool_id, tool_name
                ),
            });
        }
        toolset
            .tools
            .insert(tool_name, binding.definition.tool.clone());
    }
    Ok(())
}

pub fn register_toolset(config: &ToolsetConfig) -> ToolResult<RegisteredToolset> {
    use harness::{ToolExecutionClass, ToolExecutionSpec, ToolParallelism};
    let mut tools = BTreeMap::new();
    let mut add = |tool: ToolSpec| -> ToolResult<()> {
        let name = tool.id.clone();
        if tools.insert(name.clone(), tool).is_some() {
            return Err(ToolError::InvalidRequest {
                message: format!("duplicate tool registration {name}"),
            });
        }
        Ok(())
    };
    let blob_tools: &[&str] = if config.code_mode {
        &["blob.info", "blob.read", "blob.put"]
    } else {
        &["blob.read"]
    };
    for id in blob_tools.iter().copied() {
        add(register(
            id,
            BuiltinSettings::default(),
            ToolParallelism::ParallelSafe,
            ToolExecutionSpec::new(ToolExecutionClass::Interactive, true),
        ))?;
    }
    for (domain, operations) in [
        (BuiltinToolDomain::Vfs, config.builtin.vfs_operations()),
        (
            BuiltinToolDomain::Environment,
            config.builtin.environment.operations(),
        ),
    ] {
        for operation in operations {
            let tool = match domain {
                BuiltinToolDomain::Vfs => {
                    BuiltinTool::vfs(operation, BuiltinToolSurface::Canonical)
                }
                BuiltinToolDomain::Environment => {
                    BuiltinTool::environment(operation, BuiltinToolSurface::Canonical)
                }
            };
            add(register(
                tool.logical_id(),
                BuiltinSettings {
                    presentation: config.builtin.presentation,
                    one_shot: operation == BuiltinToolOperation::RunProcess
                        && !config.builtin.environment.continue_process,
                    ..Default::default()
                },
                tool.parallelism(),
                tool.execution_spec(),
            ))?;
        }
    }
    if let Some(search) = &config.web.search {
        add(register(
            "web.search",
            BuiltinSettings {
                allowed_domains: search.allowed_domains.clone(),
                blocked_domains: search.blocked_domains.clone(),
                ..Default::default()
            },
            ToolParallelism::ParallelSafe,
            ToolExecutionSpec::default(),
        ))?;
    }
    if config.web.fetch {
        add(register(
            "web.fetch",
            BuiltinSettings::default(),
            ToolParallelism::ParallelSafe,
            ToolExecutionSpec::new(ToolExecutionClass::RemoteInteractive, true),
        ))?;
    }
    if config.agent_message {
        for id in [
            crate::agent_list::AGENT_LIST_TOOL_ID,
            crate::agent_message::AGENT_MESSAGE_TOOL_ID,
        ] {
            add(register(
                id,
                BuiltinSettings::default(),
                ToolParallelism::ParallelSafe,
                ToolExecutionSpec::new(ToolExecutionClass::RemoteInteractive, true),
            ))?;
        }
    }
    if config.ask_user {
        add(register(
            crate::ask_user::ASK_USER_TOOL_ID,
            BuiltinSettings::default(),
            ToolParallelism::ParallelSafe,
            ToolExecutionSpec::default(),
        ))?;
    }
    if config.agent_close {
        add(register(
            crate::agent_close::AGENT_CLOSE_TOOL_ID,
            BuiltinSettings::default(),
            ToolParallelism::ParallelSafe,
            ToolExecutionSpec::new(ToolExecutionClass::RemoteInteractive, true),
        ))?;
    }
    if config.agent_configure {
        add(register(
            crate::agent_configure::AGENT_CONFIGURE_TOOL_ID,
            BuiltinSettings::default(),
            ToolParallelism::Exclusive,
            ToolExecutionSpec::new(ToolExecutionClass::RemoteInteractive, false),
        ))?;
    }
    if config.model_call {
        add(register(
            crate::model_call::MODEL_CALL_TOOL_ID,
            BuiltinSettings::default(),
            ToolParallelism::ParallelSafe,
            ToolExecutionSpec::new(ToolExecutionClass::ModelCall, true),
        ))?;
    }
    if config.universe || config.model_call {
        for id in [
            crate::universe::UNIVERSE_LIST_TOOL_ID,
            crate::universe::UNIVERSE_READ_TOOL_ID,
        ] {
            add(register(
                id,
                BuiltinSettings::default(),
                ToolParallelism::ParallelSafe,
                ToolExecutionSpec::new(ToolExecutionClass::RemoteInteractive, true),
            ))?;
        }
    }
    if config.agent_self {
        add(register(
            crate::agent_read::AGENT_READ_TOOL_ID,
            BuiltinSettings::default(),
            ToolParallelism::ParallelSafe,
            ToolExecutionSpec::new(ToolExecutionClass::RemoteInteractive, true),
        ))?;
        // Keep calls ordered and do not retry a lost response over a newer name.
        add(register(
            crate::agent_rename::AGENT_RENAME_TOOL_ID,
            BuiltinSettings::default(),
            ToolParallelism::Exclusive,
            ToolExecutionSpec::new(ToolExecutionClass::RemoteInteractive, false),
        ))?;
    }
    if config.environment_read {
        add(register(
            "environment.read",
            BuiltinSettings::default(),
            ToolParallelism::ParallelSafe,
            ToolExecutionSpec::new(ToolExecutionClass::RemoteInteractive, true),
        ))?;
    }
    if config.concurrency.enabled_or_timer() || config.builtin.environment.leaves_commands_running()
    {
        for id in [
            harness::AWAIT_TOOL_ID,
            harness::CANCEL_TOOL_ID,
            harness::DETACH_TOOL_ID,
        ] {
            add(register(
                id,
                BuiltinSettings::default(),
                ToolParallelism::Exclusive,
                ToolExecutionSpec::default(),
            ))?;
        }
        if config.concurrency.timer {
            add(register(
                harness::SLEEP_TOOL_ID,
                BuiltinSettings::default(),
                ToolParallelism::Exclusive,
                ToolExecutionSpec::default(),
            ))?;
        }
    }
    Ok(RegisteredToolset { tools })
}

#[cfg(test)]
mod tests {
    use harness::ToolName;
    use serde_json::{Value, json};

    use super::*;
    use crate::agents::AGENT_START_TOOL_NAME;
    use crate::concurrency::{
        AWAIT_TOOL_NAME, CANCEL_TOOL_NAME, DETACH_TOOL_NAME, SLEEP_TOOL_NAME,
    };
    use crate::web::fetch::WEB_FETCH_TOOL_NAME;
    use crate::web::search::WebSearchToolConfig;

    use crate::definitions::{Definition, ResolvedBuiltin};
    use crate::runtime::ToolCatalog;

    struct PresentedToolset {
        tools: BTreeMap<ToolName, ResolvedBuiltin>,
        catalog: ToolCatalog,
    }

    fn present_toolset(
        target: &ToolTarget,
        config: &ToolsetConfig,
    ) -> ToolResult<PresentedToolset> {
        let registry = super::register_toolset(config)?;
        let mut tools = BTreeMap::new();
        for tool in registry.tools.values() {
            let harness::ToolKind::Builtin(spec) = &tool.kind else {
                panic!("built-in registration");
            };
            for resolved in crate::definitions::resolve(&tool.id, spec, target)? {
                assert!(tools.insert(resolved.name.clone(), resolved).is_none());
            }
        }
        Ok(PresentedToolset {
            tools,
            catalog: ToolCatalog::from_registrations(&registry.tools, target)?,
        })
    }

    fn target(api_kind: ProviderApiKind) -> ToolTarget {
        ToolTarget::api_kind(api_kind)
    }

    fn optional_tool_names(toolset: &PresentedToolset) -> Vec<String> {
        toolset
            .tools
            .keys()
            .filter(|name| !matches!(name.as_str(), "blob_info" | "blob_read" | "blob_put"))
            .map(|name| name.as_str().to_owned())
            .collect()
    }

    fn input_schema(toolset: &PresentedToolset, name: &str) -> Value {
        let spec = toolset
            .tools
            .get(&ToolName::new(name))
            .unwrap_or_else(|| panic!("tool {name} is listed"));
        let Definition::Function(function) = &spec.definition else {
            panic!("function definition");
        };
        function.input_schema.clone()
    }

    fn native_definition(toolset: &PresentedToolset) -> Value {
        toolset
            .tools
            .values()
            .find_map(|tool| match &tool.definition {
                Definition::Native(native) => Some(native.clone()),
                Definition::Function(_) => None,
            })
            .expect("native definition")
    }

    fn property_names(schema: &Value) -> Vec<String> {
        schema["properties"]
            .as_object()
            .expect("properties")
            .keys()
            .cloned()
            .collect()
    }

    fn process_config() -> ToolsetConfig {
        let mut config = ToolsetConfig::empty();
        config.builtin.environment = EnvironmentToolsetConfig {
            run_process: true,
            continue_process: true,
            ..EnvironmentToolsetConfig::disabled()
        };
        config
    }

    #[test]
    fn scripts_get_all_blob_tools_and_others_only_read() {
        for api_kind in [
            ProviderApiKind::OpenAiResponses,
            ProviderApiKind::OpenAiCompletions,
            ProviderApiKind::AnthropicMessages,
        ] {
            for timers in [false, true] {
                let mut config = ToolsetConfig::empty();
                config.concurrency.timer = timers;
                let names = present_toolset(&target(api_kind.clone()), &config).unwrap();
                assert!(names.tools.contains_key(&ToolName::new("blob_read")));
                for name in ["blob_info", "blob_put"] {
                    assert!(!names.tools.contains_key(&ToolName::new(name)), "{name}");
                }
                config.code_mode = true;
                let toolset = present_toolset(&target(api_kind.clone()), &config).unwrap();
                for (name, id) in [
                    ("blob_info", "blob.info"),
                    ("blob_read", "blob.read"),
                    ("blob_put", "blob.put"),
                ] {
                    let definition = &toolset.tools[&ToolName::new(name)].definition;
                    let Definition::Function(definition) = definition else {
                        panic!("blob tools are host functions")
                    };
                    assert!(definition.output_schema.is_some());
                    assert_eq!(
                        toolset
                            .catalog
                            .get(&ToolName::new(name))
                            .unwrap()
                            .logical_id,
                        id
                    );
                }
                if !timers {
                    assert_eq!(toolset.tools.len(), 3);
                }
            }
        }
    }

    #[test]
    fn every_presentation_starts_commands_from_command_text() {
        let mut config = process_config();

        let responses = target(ProviderApiKind::OpenAiResponses);
        let toolset = present_toolset(&responses, &config).expect("toolset");
        assert_eq!(
            optional_tool_names(&toolset),
            vec!["await", "cancel", "detach", "exec_command", "write_stdin"]
        );
        let exec = input_schema(&toolset, "exec_command");
        assert_eq!(
            property_names(&exec),
            [
                "cmd",
                "login",
                "max_output_tokens",
                "shell",
                "tty",
                "workdir",
                "yield_time_ms"
            ]
        );
        assert_eq!(exec["required"], json!(["cmd"]));
        let write = input_schema(&toolset, "write_stdin");
        assert_eq!(
            property_names(&write),
            ["chars", "max_output_tokens", "promise", "yield_time_ms"]
        );
        assert_eq!(
            toolset
                .catalog
                .get(&ToolName::new("write_stdin"))
                .expect("binding")
                .logical_id,
            "env.continue_process"
        );

        let anthropic = target(ProviderApiKind::AnthropicMessages);
        let toolset = present_toolset(&anthropic, &config).expect("toolset");
        assert_eq!(
            optional_tool_names(&toolset),
            vec![
                "Bash",
                "BashOutput",
                "KillShell",
                "await",
                "cancel",
                "detach"
            ]
        );
        assert_eq!(
            property_names(&input_schema(&toolset, "Bash")),
            [
                "command",
                "description",
                "run_in_background",
                "shell",
                "timeout"
            ]
        );
        assert_eq!(
            property_names(&input_schema(&toolset, "BashOutput")),
            ["bash_id", "timeout"]
        );
        assert_eq!(
            property_names(&input_schema(&toolset, "KillShell")),
            ["shell_id"]
        );
        for name in ["BashOutput", "KillShell"] {
            assert_eq!(
                toolset
                    .catalog
                    .get(&ToolName::new(name))
                    .expect("binding")
                    .logical_id,
                "env.continue_process"
            );
        }

        let completions = target(ProviderApiKind::OpenAiCompletions);
        let toolset = present_toolset(&completions, &config).expect("toolset");
        assert_eq!(
            optional_tool_names(&toolset),
            vec!["await", "cancel", "detach", "exec_command", "write_stdin"]
        );
        assert_eq!(
            input_schema(&toolset, "exec_command"),
            input_schema(
                &present_toolset(&responses, &config).unwrap(),
                "exec_command"
            )
        );
        assert_eq!(
            input_schema(&toolset, "write_stdin"),
            input_schema(
                &present_toolset(&responses, &config).unwrap(),
                "write_stdin"
            )
        );

        config.builtin.presentation = BuiltinToolPresentation::Canonical;
        for api in [&responses, &anthropic, &completions] {
            let canonical = present_toolset(api, &config).expect("explicit canonical tools");
            assert_eq!(
                optional_tool_names(&canonical),
                optional_tool_names(&toolset)
            );
            for name in ["exec_command", "write_stdin"] {
                assert_eq!(input_schema(&canonical, name), input_schema(&toolset, name));
            }
        }
    }

    #[test]
    fn completions_patch_tools_require_an_explicit_presentation() {
        let target = target(ProviderApiKind::OpenAiCompletions);
        let mut machine = ToolsetConfig::empty();
        machine.builtin.environment = EnvironmentToolsetConfig::basic();
        for mut config in [ToolsetConfig::workspace(), machine] {
            let names = optional_tool_names(&present_toolset(&target, &config).unwrap());
            for name in ["read_file", "write_file", "edit_file"] {
                assert!(names.contains(&name.to_owned()), "missing {name}");
            }
            assert!(!names.contains(&"apply_patch".to_owned()));

            for presentation in [
                BuiltinToolPresentation::CodexLike,
                BuiltinToolPresentation::Canonical,
            ] {
                config.builtin.presentation = presentation;
                let names = optional_tool_names(&present_toolset(&target, &config).unwrap());
                assert!(names.contains(&"apply_patch".to_owned()));
                assert_eq!(
                    names.contains(&"edit_file".to_owned()),
                    presentation == BuiltinToolPresentation::Canonical
                );
            }

            config.builtin.vfs.apply_patch = false;
            config.builtin.environment.filesystem.apply_patch = false;
            let names = optional_tool_names(&present_toolset(&target, &config).unwrap());
            assert!(!names.contains(&"apply_patch".to_owned()));
        }
    }

    #[test]
    fn one_shot_policy_renders_the_restricted_shape_on_every_surface() {
        let mut config = process_config();
        config.builtin.environment.continue_process = false;

        let responses = target(ProviderApiKind::OpenAiResponses);
        let toolset = present_toolset(&responses, &config).expect("toolset");
        assert_eq!(optional_tool_names(&toolset), vec!["exec_command"]);
        assert_eq!(
            property_names(&input_schema(&toolset, "exec_command")),
            [
                "cmd",
                "login",
                "max_output_tokens",
                "shell",
                "timeout_ms",
                "workdir"
            ]
        );
        assert_eq!(
            toolset
                .catalog
                .get(&ToolName::new("exec_command"))
                .expect("binding")
                .adapter_id
                .as_deref(),
            Some("codex-oneshot")
        );

        let anthropic = target(ProviderApiKind::AnthropicMessages);
        let toolset = present_toolset(&anthropic, &config).expect("toolset");
        assert_eq!(optional_tool_names(&toolset), vec!["Bash"]);
        assert!(
            !property_names(&input_schema(&toolset, "Bash"))
                .contains(&"run_in_background".to_owned())
        );

        let completions = target(ProviderApiKind::OpenAiCompletions);
        let toolset = present_toolset(&completions, &config).expect("toolset");
        assert_eq!(optional_tool_names(&toolset), vec!["exec_command"]);
        assert!(
            !property_names(&input_schema(&toolset, "exec_command"))
                .contains(&"yield_time_ms".to_owned())
        );
    }

    #[test]
    fn workspace_toolset_renders_openai_canonical_builtin_tools() {
        let target = target(ProviderApiKind::OpenAiResponses);

        let toolset = present_toolset(&target, &ToolsetConfig::workspace()).expect("toolset");

        assert_eq!(
            optional_tool_names(&toolset),
            vec![
                "apply_patch",
                "file_reference",
                "glob",
                "grep",
                "list_dir",
                "read_file",
                "write_file"
            ]
        );
        assert!(toolset.catalog.get(&ToolName::new("read_file")).is_some());
    }

    #[test]
    fn read_only_vfs_toolset_includes_explicit_references() {
        let target = target(ProviderApiKind::OpenAiResponses);
        let mut config = ToolsetConfig::empty();
        config.builtin.vfs = FilesystemToolsetConfig::read_only();

        let toolset = present_toolset(&target, &config).expect("toolset");

        assert_eq!(
            optional_tool_names(&toolset),
            vec!["file_reference", "glob", "grep", "list_dir", "read_file"]
        );
        assert!(
            toolset
                .catalog
                .bindings()
                .all(|binding| binding.logical_id.starts_with("vfs.")
                    || binding.logical_id.starts_with("blob."))
        );
    }

    #[test]
    fn the_file_tools_have_the_same_names_everywhere_and_a_machine_comes_first() {
        for api_kind in [
            ProviderApiKind::OpenAiResponses,
            ProviderApiKind::OpenAiCompletions,
            ProviderApiKind::AnthropicMessages,
        ] {
            let target = target(api_kind);
            let workspace = present_toolset(&target, &ToolsetConfig::workspace()).unwrap();
            let mut config = ToolsetConfig::empty();
            config.builtin.environment.filesystem = FilesystemToolsetConfig::workspace_edit();
            let machine = present_toolset(&target, &config).unwrap();
            assert_eq!(
                optional_tool_names(&workspace),
                optional_tool_names(&machine)
            );

            // Configurations from before the rule can still have both.
            config.builtin.vfs = FilesystemToolsetConfig::workspace_edit();
            let both = present_toolset(&target, &config).unwrap();
            assert_eq!(optional_tool_names(&both), optional_tool_names(&machine));
            assert!(
                both.catalog
                    .bindings()
                    .all(|binding| !binding.logical_id.starts_with("vfs."))
            );
        }
    }

    #[test]
    fn commands_that_can_stay_running_bring_the_tools_to_wait_stop_and_detach() {
        let target = target(ProviderApiKind::OpenAiResponses);
        let mut config = process_config();
        let toolset = present_toolset(&target, &config).expect("toolset");
        let names = optional_tool_names(&toolset);
        for name in [AWAIT_TOOL_NAME, CANCEL_TOOL_NAME, DETACH_TOOL_NAME] {
            assert!(names.contains(&name.to_owned()), "missing {name}");
            assert!(toolset.catalog.get(&ToolName::new(name)).is_some());
        }
        for name in [SLEEP_TOOL_NAME, AGENT_START_TOOL_NAME] {
            assert!(!names.contains(&name.to_owned()), "unexpected {name}");
        }

        let mut files_only = ToolsetConfig::empty();
        files_only.builtin.environment.filesystem = FilesystemToolsetConfig::workspace_edit();
        config.builtin.environment.continue_process = false;
        for (case, config) in [("one shot", config), ("files only", files_only)] {
            let names = optional_tool_names(&present_toolset(&target, &config).unwrap());
            for name in [AWAIT_TOOL_NAME, CANCEL_TOOL_NAME, DETACH_TOOL_NAME] {
                assert!(
                    !names.contains(&name.to_owned()),
                    "{case}: unexpected {name}"
                );
            }
        }
    }

    #[test]
    fn agent_messages_can_be_granted_without_delegation_or_promise_tools() {
        let mut config = ToolsetConfig::empty();
        let target = target(ProviderApiKind::OpenAiResponses);
        assert!(optional_tool_names(&present_toolset(&target, &config).unwrap()).is_empty());
        config.agent_message = true;
        let toolset = present_toolset(&target, &config).unwrap();
        assert_eq!(
            optional_tool_names(&toolset),
            ["agent_list", "agent_message"]
        );
        assert_eq!(
            input_schema(&toolset, "agent_message")["required"],
            json!(["to", "text"])
        );
        assert!(
            toolset
                .catalog
                .get(&ToolName::new("agent_message"))
                .is_some()
        );
    }

    #[test]
    fn ask_user_is_registered_only_with_its_own_flag() {
        let target = target(ProviderApiKind::OpenAiResponses);
        let mut config = ToolsetConfig::empty();
        assert!(
            !optional_tool_names(&present_toolset(&target, &config).unwrap())
                .contains(&"ask_user".to_owned())
        );
        config.ask_user = true;
        let toolset = present_toolset(&target, &config).unwrap();
        assert_eq!(optional_tool_names(&toolset), ["ask_user"]);
        assert_eq!(
            input_schema(&toolset, "ask_user")["required"],
            json!(["question"])
        );
    }

    #[test]
    fn agent_close_is_registered_only_with_its_own_flag() {
        let target = target(ProviderApiKind::OpenAiResponses);
        let mut config = ToolsetConfig::empty();
        config.agent_message = true;
        assert!(
            !optional_tool_names(&present_toolset(&target, &config).unwrap())
                .contains(&"agent_close".to_owned())
        );
        config.agent_close = true;
        let toolset = present_toolset(&target, &config).unwrap();
        assert!(optional_tool_names(&toolset).contains(&"agent_close".to_owned()));
        assert_eq!(
            input_schema(&toolset, "agent_close")["required"],
            json!(["session_id"])
        );
    }

    #[test]
    fn reading_and_renaming_itself_have_their_own_flag() {
        let target = target(ProviderApiKind::OpenAiResponses);
        let mut config = ToolsetConfig::empty();
        config.agent_message = true;
        config.agent_close = true;
        assert!(
            !optional_tool_names(&present_toolset(&target, &config).unwrap())
                .contains(&"agent_rename".to_owned())
        );
        let mut config = ToolsetConfig::empty();
        config.agent_self = true;
        let toolset = present_toolset(&target, &config).unwrap();
        assert_eq!(
            optional_tool_names(&toolset),
            ["agent_read", "agent_rename"]
        );
        assert_eq!(
            input_schema(&toolset, "agent_rename")["required"],
            json!(["name"])
        );
    }

    #[test]
    fn environment_read_is_registered_when_asked_for() {
        let target = target(ProviderApiKind::OpenAiResponses);
        let disabled = present_toolset(&target, &ToolsetConfig::empty()).expect("disabled toolset");
        assert!(
            optional_tool_names(&disabled)
                .iter()
                .all(|name| !name.starts_with("environment_"))
        );

        let mut config = ToolsetConfig::empty();
        config.environment_read = true;
        let read_only = present_toolset(&target, &config).expect("environment read toolset");
        assert_eq!(optional_tool_names(&read_only), vec!["environment_read"]);
    }

    #[test]
    fn model_calls_bring_the_tools_that_find_models() {
        let mut config = ToolsetConfig::empty();
        config.model_call = true;
        for api_kind in [
            ProviderApiKind::OpenAiResponses,
            ProviderApiKind::OpenAiCompletions,
            ProviderApiKind::AnthropicMessages,
        ] {
            for universe in [false, true] {
                config.universe = universe;
                let toolset = present_toolset(&target(api_kind.clone()), &config).unwrap();
                assert_eq!(
                    optional_tool_names(&toolset),
                    ["model_call", "universe_list", "universe_read"]
                );
            }
        }
        let tool = &super::register_toolset(&config).unwrap().tools[&ToolId::new("model.call")];
        assert_eq!(
            tool.execution,
            harness::ToolExecutionSpec::new(harness::ToolExecutionClass::ModelCall, true)
        );
        assert_eq!(tool.parallelism, harness::ToolParallelism::ParallelSafe);
    }

    #[test]
    fn timer_toolset_adds_sleep_and_concurrency_tools() {
        let target = target(ProviderApiKind::OpenAiResponses);
        let mut config = ToolsetConfig::empty();
        config.concurrency = ConcurrencyToolsetConfig::timer();

        let toolset = present_toolset(&target, &config).expect("toolset");
        let names = optional_tool_names(&toolset);

        assert!(names.contains(&AWAIT_TOOL_NAME.to_owned()));
        assert!(names.contains(&CANCEL_TOOL_NAME.to_owned()));
        assert!(names.contains(&SLEEP_TOOL_NAME.to_owned()));
        assert!(!names.contains(&AGENT_START_TOOL_NAME.to_owned()));
    }

    #[test]
    fn builtin_tool_presentation_defaults_to_claude_style_for_anthropic() {
        let target = target(ProviderApiKind::AnthropicMessages);
        let mut config = ToolsetConfig::empty();
        config.builtin = BuiltinToolsetConfig {
            vfs: FilesystemToolsetConfig {
                read_file: true,
                ..FilesystemToolsetConfig::disabled()
            },
            ..BuiltinToolsetConfig::disabled()
        };

        let toolset = present_toolset(&target, &config).expect("toolset");

        assert_eq!(
            optional_tool_names(&toolset),
            vec!["Read", "file_reference"]
        );
        assert!(
            input_schema(&toolset, "Read")["properties"]
                .get("file_path")
                .is_some()
        );
    }

    #[test]
    fn workspace_provider_default_omits_builtin_tools_unsupported_by_provider_surface() {
        let target = target(ProviderApiKind::AnthropicMessages);

        let toolset = present_toolset(&target, &ToolsetConfig::workspace()).expect("toolset");

        assert_eq!(
            optional_tool_names(&toolset),
            vec![
                "Edit",
                "Glob",
                "Grep",
                "ListDir",
                "Read",
                "Write",
                "file_reference"
            ]
        );
    }

    #[test]
    fn web_search_adds_provider_native_tool_and_defaults_patch() {
        let target = target(ProviderApiKind::OpenAiResponses);
        let mut config = ToolsetConfig::empty();
        config.web.search = Some(WebSearchToolConfig::new(
            vec!["docs.rs".to_owned()],
            Vec::new(),
        ));

        let toolset = present_toolset(&target, &config).expect("toolset");

        assert_eq!(optional_tool_names(&toolset), vec!["web_search"]);
        assert!(
            toolset
                .catalog
                .bindings()
                .all(|binding| binding.logical_id.starts_with("blob."))
        );
        let native = native_definition(&toolset);
        assert_eq!(
            native,
            json!({
                "type": "web_search",
                "external_web_access": false,
                "filters": { "allowed_domains": ["docs.rs"] }
            })
        );
    }

    #[test]
    fn web_search_uses_anthropic_hosted_tool() {
        let target = target(ProviderApiKind::AnthropicMessages);
        let mut config = ToolsetConfig::empty();
        config.web.search = Some(WebSearchToolConfig::default());

        let toolset = present_toolset(&target, &config).expect("toolset");

        assert_eq!(optional_tool_names(&toolset), vec!["web_search"]);
        assert!(
            toolset
                .catalog
                .bindings()
                .all(|binding| binding.logical_id.starts_with("blob."))
        );
        let native = native_definition(&toolset);
        assert_eq!(native["type"], json!("web_search_20250305"));
    }

    #[test]
    fn web_fetch_adds_standard_function_tool_and_catalog_binding() {
        let target = target(ProviderApiKind::OpenAiResponses);
        let mut config = ToolsetConfig::empty();
        config.web.fetch = true;

        let toolset = present_toolset(&target, &config).expect("toolset");

        assert_eq!(optional_tool_names(&toolset), vec![WEB_FETCH_TOOL_NAME]);
        assert!(
            toolset
                .catalog
                .get(&ToolName::new(WEB_FETCH_TOOL_NAME))
                .is_some()
        );
        let _spec = toolset
            .tools
            .get(&ToolName::new(WEB_FETCH_TOOL_NAME))
            .expect("web_fetch spec");
    }

    #[test]
    fn web_fetch_uses_anthropic_hosted_tool_without_local_binding() {
        let target = target(ProviderApiKind::AnthropicMessages);
        let mut config = ToolsetConfig::empty();
        config.web.fetch = true;

        let toolset = present_toolset(&target, &config).expect("toolset");

        assert_eq!(optional_tool_names(&toolset), vec![WEB_FETCH_TOOL_NAME]);
        assert!(
            toolset
                .catalog
                .bindings()
                .all(|binding| binding.logical_id.starts_with("blob."))
        );
        let spec = toolset
            .tools
            .get(&ToolName::new(WEB_FETCH_TOOL_NAME))
            .expect("web_fetch spec");
        assert!(matches!(spec.definition, Definition::Native(_)));
    }
}
