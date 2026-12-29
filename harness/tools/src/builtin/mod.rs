//! Built-in filesystem and environment action tool definitions.
//!
//! A built-in tool is one substrate operation presented on one surface. The
//! substrate is the same for every provider; a surface is a mapping table
//! plus text, and never changes what the substrate does. A surface may
//! present one operation as more than one tool (Claude Code's `BashOutput`
//! and `KillShell` are both `continue_process`), and a toolset may restrict
//! the process tools to a one-shot shape that omits the handle path.

use harness::{ToolExecutionClass, ToolExecutionSpec, ToolId, ToolName, ToolParallelism};
use serde_json::Value;

use crate::{
    environment::EnvironmentToolContext,
    error::{ToolError, ToolResult},
    fs::FsToolContext,
    runtime::{ToolBinding, ToolInvocationOutput, ToolTarget},
};

mod canonical;
mod claude;
mod codex;
mod process_output;
mod shared;

pub use process_output::{command_payload, command_payload_text, command_summary};

#[cfg(test)]
mod output_schema_tests;

/// The sentence of every read-file description that says how media reads
/// come back. Descriptions are written for a model that reads images and
/// PDFs; a provider adapter that knows its model reads less swaps this
/// sentence for [`read_file_media_sentence`] when it lowers the tool, so
/// nothing about the model is stored with the tool.
pub const READ_FILE_MEDIA_SENTENCE: &str = "Images (PNG, JPEG, GIF, WebP) and PDFs are shown to you as media and named by a media: handle. Use [label](media:handle) to link them or ![description](media:handle) to display an image inline.";

/// The media sentence of a read-file description for a model that reads
/// images when `images` and PDFs when `pdfs`; [`READ_FILE_MEDIA_SENTENCE`]
/// when it reads both.
pub fn read_file_media_sentence(images: bool, pdfs: bool) -> &'static str {
    match (images, pdfs) {
        (true, true) => READ_FILE_MEDIA_SENTENCE,
        (true, false) => {
            "Images (PNG, JPEG, GIF, WebP) are shown to you as media and named by a media: handle; PDFs are not shown to this model. Use [label](media:handle) to link them or ![description](media:handle) to display an image inline."
        }
        (false, true) => {
            "PDFs are shown to you as media and named by a media: handle; images are not shown to this model. Use [label](media:handle) to link them or ![description](media:handle) to display an image inline."
        }
        (false, false) => {
            "This model cannot view images or PDFs: reading one shows only its media: handle, which you can still link with [label](media:handle)."
        }
    }
}

pub use crate::environment::tools::{
    ContinueProcessArgs, RunProcessArgs, invoke_continue_process, invoke_run_process,
};
pub use crate::fs::tools::{
    ApplyPatchArgs, ApplyPatchResult, EditFileArgs, EditFileResult, GlobArgs, GlobResult, GrepArgs,
    GrepMatch, GrepResult, ListDirArgs, ListDirEntry, ReadFileArgs, ReadFileResult, WriteFileArgs,
    WriteFileResult, invoke_apply_patch, invoke_edit_file, invoke_glob, invoke_grep,
    invoke_list_dir, invoke_read_file, invoke_write_file,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum BuiltinToolOperation {
    Reference,
    ReadFile,
    WriteFile,
    EditFile,
    ApplyPatch,
    Grep,
    Glob,
    ListDir,
    RunProcess,
    ContinueProcess,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum BuiltinToolSurface {
    Canonical,
    CodexLike,
    ClaudeCodeLike,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum BuiltinToolDomain {
    Vfs,
    Environment,
}

/// Where the file tools work, at the end of each of their descriptions.
const MACHINE_FILES_SENTENCE: &str = " Works on the files of this session's environment.";
const WORKSPACE_FILES_SENTENCE: &str = " Works on the files of the workspaces attached to this session. They are not on a machine, so commands cannot be run on them.";

/// Resources used by a built-in call, independent of its catalog family. A call that
/// continues a command goes to the machine the command runs on, also after the session moved.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BuiltinToolRequirements {
    pub vfs: bool,
    pub active_environment: bool,
}

impl BuiltinToolRequirements {
    pub fn for_id(id: &ToolId) -> Self {
        BuiltinTool::from_logical_id(id.as_str())
            .map(|tool| tool.requirements())
            .unwrap_or_default()
    }
}

/// Which of a surface's presentations of an operation this tool is. Only
/// the Claude-Code-like `continue_process` has more than one.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum BuiltinToolVariant {
    Primary,
    /// `KillShell`: `continue_process` with `signal: kill`.
    Kill,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct BuiltinTool {
    domain: BuiltinToolDomain,
    operation: BuiltinToolOperation,
    surface: BuiltinToolSurface,
    variant: BuiltinToolVariant,
    /// The toolset omits the handle path: the run tool is rendered in its
    /// restricted shape and the continue tool is absent.
    one_shot: bool,
}

#[derive(Clone, Copy)]
pub enum BuiltinToolContext<'a> {
    Vfs {
        filesystem: &'a FsToolContext,
        attachments: &'a [vfs::ResolvedWorkspaceAttachment],
    },
    Environment(&'a EnvironmentToolContext),
}

impl<'a> BuiltinToolContext<'a> {
    pub fn filesystem(self) -> ToolResult<&'a FsToolContext> {
        match self {
            Self::Vfs {
                filesystem: ctx, ..
            } => Ok(ctx),
            Self::Environment(ctx) => {
                ctx.filesystem
                    .as_ref()
                    .ok_or_else(|| ToolError::UnsupportedCapability {
                        message: "environment_filesystem_unavailable".to_owned(),
                    })
            }
        }
    }

    pub fn environment(self) -> ToolResult<&'a EnvironmentToolContext> {
        match self {
            Self::Environment(ctx) => Ok(ctx),
            Self::Vfs { .. } => Err(ToolError::InvalidRequest {
                message: "environment tool cannot use a VFS context".to_owned(),
            }),
        }
    }

    pub fn blobs(self) -> &'a std::sync::Arc<dyn harness::storage::BlobStore> {
        match self {
            Self::Vfs {
                filesystem: ctx, ..
            } => &ctx.blobs,
            Self::Environment(ctx) => &ctx.blobs,
        }
    }

    pub fn limits(self) -> crate::limits::ToolLimits {
        match self {
            Self::Vfs {
                filesystem: ctx, ..
            } => ctx.limits,
            Self::Environment(ctx) => ctx.limits,
        }
    }

    pub fn drain_tool_effects(self) -> Vec<harness::ToolEffect> {
        match self {
            Self::Vfs {
                filesystem: ctx, ..
            } => ctx.fs.drain_tool_effects(),
            Self::Environment(ctx) => ctx
                .filesystem
                .as_ref()
                .map_or_else(Vec::new, |ctx| ctx.fs.drain_tool_effects()),
        }
    }
}

const ADAPTER_CANONICAL: &str = "canonical";
const ADAPTER_CODEX: &str = "codex";
const ADAPTER_CLAUDE: &str = "claude";
const ADAPTER_ONE_SHOT_SUFFIX: &str = "-oneshot";

impl BuiltinTool {
    pub fn with_surface(mut self, surface: BuiltinToolSurface) -> Self {
        self.surface = surface;
        self
    }
    pub const fn environment(operation: BuiltinToolOperation, surface: BuiltinToolSurface) -> Self {
        Self {
            domain: BuiltinToolDomain::Environment,
            operation,
            surface,
            variant: BuiltinToolVariant::Primary,
            one_shot: false,
        }
    }

    pub const fn environment_canonical(operation: BuiltinToolOperation) -> Self {
        Self::environment(operation, BuiltinToolSurface::Canonical)
    }

    pub const fn vfs(operation: BuiltinToolOperation, surface: BuiltinToolSurface) -> Self {
        assert!(matches!(
            operation,
            BuiltinToolOperation::Reference
                | BuiltinToolOperation::ReadFile
                | BuiltinToolOperation::WriteFile
                | BuiltinToolOperation::EditFile
                | BuiltinToolOperation::ApplyPatch
                | BuiltinToolOperation::Grep
                | BuiltinToolOperation::Glob
                | BuiltinToolOperation::ListDir
        ));
        Self {
            domain: BuiltinToolDomain::Vfs,
            operation,
            surface,
            variant: BuiltinToolVariant::Primary,
            one_shot: false,
        }
    }

    pub const fn with_one_shot(mut self, one_shot: bool) -> Self {
        self.one_shot = one_shot;
        self
    }

    const fn kill_variant(mut self) -> Self {
        self.variant = BuiltinToolVariant::Kill;
        self
    }

    /// Every tool this surface renders for the operation: the primary one,
    /// plus `KillShell` for the Claude-Code-like continue operation.
    pub fn variants(self) -> Vec<Self> {
        if self.has_kill_variant() {
            vec![self, self.kill_variant()]
        } else {
            vec![self]
        }
    }

    const fn has_kill_variant(self) -> bool {
        matches!(
            (self.domain, self.surface, self.operation),
            (
                BuiltinToolDomain::Environment,
                BuiltinToolSurface::ClaudeCodeLike,
                BuiltinToolOperation::ContinueProcess
            )
        )
    }

    pub const fn operation(self) -> BuiltinToolOperation {
        self.operation
    }

    pub const fn surface(self) -> BuiltinToolSurface {
        self.surface
    }

    pub const fn domain(self) -> BuiltinToolDomain {
        self.domain
    }

    pub const fn requirements(self) -> BuiltinToolRequirements {
        BuiltinToolRequirements {
            vfs: matches!(self.domain, BuiltinToolDomain::Vfs),
            active_environment: matches!(self.domain, BuiltinToolDomain::Environment)
                && !matches!(self.operation, BuiltinToolOperation::ContinueProcess),
        }
    }

    pub const fn variant(self) -> BuiltinToolVariant {
        self.variant
    }

    pub const fn one_shot(self) -> bool {
        self.one_shot
    }

    pub const fn logical_id(self) -> &'static str {
        match (self.domain, self.operation) {
            (BuiltinToolDomain::Vfs, BuiltinToolOperation::Reference) => "vfs.reference",
            (BuiltinToolDomain::Vfs, BuiltinToolOperation::ReadFile) => "vfs.read_file",
            (BuiltinToolDomain::Vfs, BuiltinToolOperation::WriteFile) => "vfs.write_file",
            (BuiltinToolDomain::Vfs, BuiltinToolOperation::EditFile) => "vfs.edit_file",
            (BuiltinToolDomain::Vfs, BuiltinToolOperation::ApplyPatch) => "vfs.apply_patch",
            (BuiltinToolDomain::Vfs, BuiltinToolOperation::Grep) => "vfs.grep",
            (BuiltinToolDomain::Vfs, BuiltinToolOperation::Glob) => "vfs.glob",
            (BuiltinToolDomain::Vfs, BuiltinToolOperation::ListDir) => "vfs.list_dir",
            (BuiltinToolDomain::Environment, BuiltinToolOperation::ReadFile) => "env.read_file",
            (BuiltinToolDomain::Environment, BuiltinToolOperation::Reference) => "env.reference",
            (BuiltinToolDomain::Environment, BuiltinToolOperation::WriteFile) => "env.write_file",
            (BuiltinToolDomain::Environment, BuiltinToolOperation::EditFile) => "env.edit_file",
            (BuiltinToolDomain::Environment, BuiltinToolOperation::ApplyPatch) => "env.apply_patch",
            (BuiltinToolDomain::Environment, BuiltinToolOperation::Grep) => "env.grep",
            (BuiltinToolDomain::Environment, BuiltinToolOperation::Glob) => "env.glob",
            (BuiltinToolDomain::Environment, BuiltinToolOperation::ListDir) => "env.list_dir",
            (BuiltinToolDomain::Environment, BuiltinToolOperation::RunProcess) => {
                harness::RUN_PROCESS_TOOL_ID
            }
            (BuiltinToolDomain::Environment, BuiltinToolOperation::ContinueProcess) => {
                harness::CONTINUE_PROCESS_TOOL_ID
            }
            (
                BuiltinToolDomain::Vfs,
                BuiltinToolOperation::RunProcess | BuiltinToolOperation::ContinueProcess,
            ) => unreachable!(),
        }
    }

    /// The same for a machine and for attached workspaces: a session has only one of them.
    pub fn name_str(self) -> &'static str {
        match (self.surface, self.operation, self.variant) {
            (_, BuiltinToolOperation::Reference, _) => "file_reference",
            (
                BuiltinToolSurface::Canonical | BuiltinToolSurface::CodexLike,
                BuiltinToolOperation::ReadFile,
                _,
            ) => "read_file",
            (
                BuiltinToolSurface::Canonical | BuiltinToolSurface::CodexLike,
                BuiltinToolOperation::WriteFile,
                _,
            ) => "write_file",
            (
                BuiltinToolSurface::Canonical | BuiltinToolSurface::CodexLike,
                BuiltinToolOperation::EditFile,
                _,
            ) => "edit_file",
            (
                BuiltinToolSurface::Canonical | BuiltinToolSurface::CodexLike,
                BuiltinToolOperation::ApplyPatch,
                _,
            ) => "apply_patch",
            (
                BuiltinToolSurface::Canonical | BuiltinToolSurface::CodexLike,
                BuiltinToolOperation::Grep,
                _,
            ) => "grep",
            (
                BuiltinToolSurface::Canonical | BuiltinToolSurface::CodexLike,
                BuiltinToolOperation::Glob,
                _,
            ) => "glob",
            (
                BuiltinToolSurface::Canonical | BuiltinToolSurface::CodexLike,
                BuiltinToolOperation::ListDir,
                _,
            ) => "list_dir",
            // There are two ways to present commands, and the neutral surface uses
            // the one most models know.
            (
                BuiltinToolSurface::Canonical | BuiltinToolSurface::CodexLike,
                BuiltinToolOperation::RunProcess,
                _,
            ) => "exec_command",
            (
                BuiltinToolSurface::Canonical | BuiltinToolSurface::CodexLike,
                BuiltinToolOperation::ContinueProcess,
                _,
            ) => "write_stdin",
            (BuiltinToolSurface::ClaudeCodeLike, BuiltinToolOperation::ReadFile, _) => "Read",
            (BuiltinToolSurface::ClaudeCodeLike, BuiltinToolOperation::WriteFile, _) => "Write",
            (BuiltinToolSurface::ClaudeCodeLike, BuiltinToolOperation::EditFile, _) => "Edit",
            (BuiltinToolSurface::ClaudeCodeLike, BuiltinToolOperation::Grep, _) => "Grep",
            (BuiltinToolSurface::ClaudeCodeLike, BuiltinToolOperation::Glob, _) => "Glob",
            (BuiltinToolSurface::ClaudeCodeLike, BuiltinToolOperation::RunProcess, _) => "Bash",
            (BuiltinToolSurface::ClaudeCodeLike, BuiltinToolOperation::ApplyPatch, _) => {
                "apply_patch"
            }
            (BuiltinToolSurface::ClaudeCodeLike, BuiltinToolOperation::ListDir, _) => "ListDir",
            (
                BuiltinToolSurface::ClaudeCodeLike,
                BuiltinToolOperation::ContinueProcess,
                BuiltinToolVariant::Primary,
            ) => "BashOutput",
            (
                BuiltinToolSurface::ClaudeCodeLike,
                BuiltinToolOperation::ContinueProcess,
                BuiltinToolVariant::Kill,
            ) => "KillShell",
        }
    }

    pub fn name(self, _target: &ToolTarget) -> ToolName {
        ToolName::new(self.name_str())
    }

    pub fn from_logical_id(logical_id: &str) -> Option<Self> {
        Some(match logical_id {
            "vfs.read_file" => Self::vfs(
                BuiltinToolOperation::ReadFile,
                BuiltinToolSurface::Canonical,
            ),
            "vfs.write_file" => Self::vfs(
                BuiltinToolOperation::WriteFile,
                BuiltinToolSurface::Canonical,
            ),
            "vfs.edit_file" => Self::vfs(
                BuiltinToolOperation::EditFile,
                BuiltinToolSurface::Canonical,
            ),
            "vfs.apply_patch" => Self::vfs(
                BuiltinToolOperation::ApplyPatch,
                BuiltinToolSurface::Canonical,
            ),
            "vfs.grep" => Self::vfs(BuiltinToolOperation::Grep, BuiltinToolSurface::Canonical),
            "vfs.glob" => Self::vfs(BuiltinToolOperation::Glob, BuiltinToolSurface::Canonical),
            "vfs.list_dir" => {
                Self::vfs(BuiltinToolOperation::ListDir, BuiltinToolSurface::Canonical)
            }
            "vfs.reference" => Self::vfs(
                BuiltinToolOperation::Reference,
                BuiltinToolSurface::Canonical,
            ),
            "env.read_file" => Self::environment(
                BuiltinToolOperation::ReadFile,
                BuiltinToolSurface::Canonical,
            ),
            "env.reference" => Self::environment(
                BuiltinToolOperation::Reference,
                BuiltinToolSurface::Canonical,
            ),
            "env.write_file" => Self::environment(
                BuiltinToolOperation::WriteFile,
                BuiltinToolSurface::Canonical,
            ),
            "env.edit_file" => Self::environment(
                BuiltinToolOperation::EditFile,
                BuiltinToolSurface::Canonical,
            ),
            "env.apply_patch" => Self::environment(
                BuiltinToolOperation::ApplyPatch,
                BuiltinToolSurface::Canonical,
            ),
            "env.grep" => {
                Self::environment(BuiltinToolOperation::Grep, BuiltinToolSurface::Canonical)
            }
            "env.glob" => {
                Self::environment(BuiltinToolOperation::Glob, BuiltinToolSurface::Canonical)
            }
            "env.list_dir" => {
                Self::environment(BuiltinToolOperation::ListDir, BuiltinToolSurface::Canonical)
            }
            harness::RUN_PROCESS_TOOL_ID => Self::environment(
                BuiltinToolOperation::RunProcess,
                BuiltinToolSurface::Canonical,
            ),
            harness::CONTINUE_PROCESS_TOOL_ID => Self::environment(
                BuiltinToolOperation::ContinueProcess,
                BuiltinToolSurface::Canonical,
            ),
            _ => return None,
        })
    }

    /// Resolves a catalog binding back to the tool that rendered it. The
    /// adapter id carries the surface and the one-shot policy; the tool name
    /// picks the variant when a surface renders the operation twice.
    pub fn from_binding(
        logical_id: &str,
        adapter_id: Option<&str>,
        tool_name: &str,
    ) -> Option<Self> {
        let mut tool = Self::from_logical_id(logical_id)?;
        let adapter_id = adapter_id.unwrap_or(ADAPTER_CANONICAL);
        let (surface_id, one_shot) = match adapter_id.strip_suffix(ADAPTER_ONE_SHOT_SUFFIX) {
            Some(surface_id) => (surface_id, true),
            None => (adapter_id, false),
        };
        tool.surface = match surface_id {
            ADAPTER_CANONICAL => BuiltinToolSurface::Canonical,
            ADAPTER_CODEX => BuiltinToolSurface::CodexLike,
            ADAPTER_CLAUDE => BuiltinToolSurface::ClaudeCodeLike,
            _ => return None,
        };
        tool.one_shot = one_shot;
        if tool.has_kill_variant() && tool.kill_variant().name_str() == tool_name {
            tool = tool.kill_variant();
        }
        Some(tool)
    }

    fn adapter_id(self) -> String {
        let surface = match self.surface {
            BuiltinToolSurface::Canonical => ADAPTER_CANONICAL,
            BuiltinToolSurface::CodexLike => ADAPTER_CODEX,
            BuiltinToolSurface::ClaudeCodeLike => ADAPTER_CLAUDE,
        };
        if self.one_shot {
            format!("{surface}{ADAPTER_ONE_SHOT_SUFFIX}")
        } else {
            surface.to_owned()
        }
    }

    pub const fn requires_write(self) -> bool {
        matches!(
            self.operation,
            BuiltinToolOperation::WriteFile
                | BuiltinToolOperation::EditFile
                | BuiltinToolOperation::ApplyPatch
        )
    }

    pub const fn requires_process(self) -> bool {
        matches!(
            self.operation,
            BuiltinToolOperation::RunProcess | BuiltinToolOperation::ContinueProcess
        )
    }

    pub const fn is_filesystem_operation(self) -> bool {
        !self.requires_process()
    }

    pub const fn parallelism(self) -> ToolParallelism {
        match self.operation {
            BuiltinToolOperation::Reference
            | BuiltinToolOperation::ReadFile
            | BuiltinToolOperation::Grep
            | BuiltinToolOperation::Glob
            | BuiltinToolOperation::ListDir
            // Models put commands that depend on each other into one call.
            | BuiltinToolOperation::RunProcess => ToolParallelism::ParallelSafe,
            BuiltinToolOperation::WriteFile
            | BuiltinToolOperation::EditFile
            | BuiltinToolOperation::ApplyPatch
            | BuiltinToolOperation::ContinueProcess => ToolParallelism::Exclusive,
        }
    }

    pub const fn execution_spec(self) -> ToolExecutionSpec {
        if matches!(self.domain, BuiltinToolDomain::Environment)
            && matches!(
                self.operation,
                BuiltinToolOperation::Reference | BuiltinToolOperation::WriteFile
            )
        {
            // Files can have any size, so these get more time than others. A call that
            // failed is not repeated by itself; the next one goes on where it can.
            return ToolExecutionSpec {
                class: ToolExecutionClass::Bulk,
                retry_safe: false,
            };
        }
        match self.operation {
            BuiltinToolOperation::Reference
            | BuiltinToolOperation::ReadFile
            | BuiltinToolOperation::Grep
            | BuiltinToolOperation::Glob
            | BuiltinToolOperation::ListDir => ToolExecutionSpec {
                class: ToolExecutionClass::Interactive,
                retry_safe: true,
            },
            BuiltinToolOperation::WriteFile
            | BuiltinToolOperation::EditFile
            | BuiltinToolOperation::ApplyPatch => ToolExecutionSpec {
                class: ToolExecutionClass::Interactive,
                retry_safe: false,
            },
            // A repeated start finds the command it started before. Repeated input
            // would be typed twice.
            BuiltinToolOperation::RunProcess | BuiltinToolOperation::ContinueProcess => {
                ToolExecutionSpec {
                    class: ToolExecutionClass::Process,
                    retry_safe: matches!(self.operation, BuiltinToolOperation::RunProcess),
                }
            }
        }
    }

    pub fn binding(self, target: &ToolTarget) -> ToolBinding {
        ToolBinding::new(self.name(target), self.logical_id()).with_adapter_id(self.adapter_id())
    }

    pub fn definition(
        self,
        target: &ToolTarget,
        scoped_paths: bool,
    ) -> ToolResult<crate::runtime::FunctionDefinition> {
        Ok(crate::runtime::FunctionDefinition::new(
            self.name_str(),
            self.description(scoped_paths)?,
            self.input_schema(target)?,
        )
        .with_output_schema(self.output_schema()))
    }

    /// The structured `output_json` projection, independent of the text rendered
    /// for a provider. Adapter-specific result variants remain explicit.
    pub fn output_schema(self) -> Value {
        use crate::definitions::output_schema_for;
        use crate::fs::tools::ListDirResult;

        match self.operation {
            BuiltinToolOperation::Reference => {
                output_schema_for::<crate::content::ContentDescriptor>()
            }
            BuiltinToolOperation::ReadFile => output_schema_for::<ReadFileResult>(),
            BuiltinToolOperation::WriteFile => output_schema_for::<WriteFileResult>(),
            BuiltinToolOperation::EditFile
                if self.surface == BuiltinToolSurface::ClaudeCodeLike =>
            {
                output_schema_for::<claude::EditResult>()
            }
            BuiltinToolOperation::EditFile => output_schema_for::<EditFileResult>(),
            BuiltinToolOperation::ApplyPatch => output_schema_for::<ApplyPatchResult>(),
            BuiltinToolOperation::Grep => output_schema_for::<GrepResult>(),
            BuiltinToolOperation::Glob => output_schema_for::<GlobResult>(),
            BuiltinToolOperation::ListDir => output_schema_for::<ListDirResult>(),
            BuiltinToolOperation::RunProcess | BuiltinToolOperation::ContinueProcess => {
                output_schema_for::<process_output::ProcessToolOutput>()
            }
        }
    }

    fn description(self, scoped_paths: bool) -> ToolResult<String> {
        let description = match self.surface {
            BuiltinToolSurface::Canonical => Ok(canonical::description(self, scoped_paths)),
            BuiltinToolSurface::CodexLike => Ok(codex::description(self, scoped_paths)),
            BuiltinToolSurface::ClaudeCodeLike => claude::description(self, scoped_paths),
        }?;
        let boundary = match self.domain {
            BuiltinToolDomain::Vfs => WORKSPACE_FILES_SENTENCE,
            BuiltinToolDomain::Environment if self.is_filesystem_operation() => {
                MACHINE_FILES_SENTENCE
            }
            // A running command is found by its promise, on whichever environment
            // it was started.
            BuiltinToolDomain::Environment
                if self.operation == BuiltinToolOperation::ContinueProcess =>
            {
                " Reaches the command on the environment where it was started, also when another one is active."
            }
            BuiltinToolDomain::Environment => " Operates only in this session's environment.",
        };
        Ok(format!("{description}{boundary}"))
    }

    fn input_schema(self, _target: &ToolTarget) -> ToolResult<Value> {
        match self.surface {
            BuiltinToolSurface::Canonical => Ok(canonical::input_schema(self)),
            BuiltinToolSurface::CodexLike => Ok(codex::input_schema(self)),
            BuiltinToolSurface::ClaudeCodeLike => claude::input_schema(self),
        }
    }

    pub async fn invoke_json(
        self,
        ctx: BuiltinToolContext<'_>,
        arguments: Value,
    ) -> ToolResult<ToolInvocationOutput> {
        match self.surface {
            BuiltinToolSurface::Canonical => canonical::invoke_json(self, ctx, arguments).await,
            BuiltinToolSurface::CodexLike => codex::invoke_json(self, ctx, arguments).await,
            BuiltinToolSurface::ClaudeCodeLike => claude::invoke_json(self, ctx, arguments).await,
        }
    }
}

impl BuiltinToolOperation {
    pub(super) fn name_for_error(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            Self::ReadFile => "read_file",
            Self::WriteFile => "write_file",
            Self::EditFile => "edit_file",
            Self::ApplyPatch => "apply_patch",
            Self::Grep => "grep",
            Self::Glob => "glob",
            Self::ListDir => "list_dir",
            Self::RunProcess => "run_process",
            Self::ContinueProcess => "continue_process",
        }
    }
}

#[cfg(test)]
mod tests {
    use harness::ProviderApiKind;
    use serde_json::json;

    use super::*;
    use crate::runtime::decode_args;

    const SURFACES: [BuiltinToolSurface; 3] = [
        BuiltinToolSurface::Canonical,
        BuiltinToolSurface::CodexLike,
        BuiltinToolSurface::ClaudeCodeLike,
    ];

    fn target() -> ToolTarget {
        ToolTarget::api_kind(ProviderApiKind::OpenAiResponses)
    }

    #[test]
    fn tools_for_files_of_any_size_get_more_time() {
        for surface in [
            BuiltinToolSurface::Canonical,
            BuiltinToolSurface::CodexLike,
            BuiltinToolSurface::ClaudeCodeLike,
        ] {
            for operation in [
                BuiltinToolOperation::Reference,
                BuiltinToolOperation::WriteFile,
            ] {
                let policy = BuiltinTool::environment(operation, surface).execution_spec();
                assert_eq!(policy.class, ToolExecutionClass::Bulk);
                assert!(!policy.retry_safe);
            }
            let metadata_reference =
                BuiltinTool::vfs(BuiltinToolOperation::Reference, surface).execution_spec();
            assert_eq!(metadata_reference.class, ToolExecutionClass::Interactive);
            assert!(metadata_reference.retry_safe);
        }
    }

    #[test]
    fn requirements_follow_the_place_a_tool_works_in() {
        assert_eq!(
            BuiltinToolRequirements::for_id(&ToolId::new("vfs.read_file")),
            BuiltinToolRequirements {
                vfs: true,
                active_environment: false
            }
        );
        assert_eq!(
            BuiltinToolRequirements::for_id(&ToolId::new("env.run_process")),
            BuiltinToolRequirements {
                vfs: false,
                active_environment: true
            }
        );
        // The machine of a running command need not be the one of the session.
        for id in ["env.continue_process", "web.fetch"] {
            assert_eq!(
                BuiltinToolRequirements::for_id(&ToolId::new(id)),
                BuiltinToolRequirements::default()
            );
        }
    }

    #[test]
    fn every_read_file_description_carries_the_shared_media_sentence() {
        for surface in [
            BuiltinToolSurface::Canonical,
            BuiltinToolSurface::CodexLike,
            BuiltinToolSurface::ClaudeCodeLike,
        ] {
            for tool in [
                BuiltinTool::vfs(BuiltinToolOperation::ReadFile, surface),
                BuiltinTool::environment(BuiltinToolOperation::ReadFile, surface),
            ] {
                for scoped_paths in [false, true] {
                    let description = tool.description(scoped_paths).unwrap();
                    assert_eq!(
                        description.matches(READ_FILE_MEDIA_SENTENCE).count(),
                        1,
                        "{tool:?}: {description}"
                    );
                }
            }
        }
    }

    #[test]
    fn only_files_of_a_machine_can_be_read_as_of_a_revision() {
        let target = ToolTarget::api_kind(harness::ProviderApiKind::OpenAiResponses);
        for surface in [
            BuiltinToolSurface::Canonical,
            BuiltinToolSurface::CodexLike,
            BuiltinToolSurface::ClaudeCodeLike,
        ] {
            let has_revision = |tool: BuiltinTool| {
                let schema = tool.input_schema(&target).unwrap();
                schema["properties"].get("revision").is_some()
            };
            let operation = BuiltinToolOperation::ReadFile;
            assert!(has_revision(BuiltinTool::environment(operation, surface)));
            assert!(!has_revision(BuiltinTool::vfs(operation, surface)));
        }
    }

    #[test]
    fn the_read_file_media_sentence_names_what_the_model_reads() {
        assert_eq!(
            read_file_media_sentence(true, true),
            READ_FILE_MEDIA_SENTENCE
        );
        let images_only = read_file_media_sentence(true, false);
        assert!(images_only.contains("PDFs are not shown to this model"));
        let pdfs_only = read_file_media_sentence(false, true);
        assert!(pdfs_only.contains("images are not shown to this model"));
        let text_only = read_file_media_sentence(false, false);
        assert!(text_only.starts_with("This model cannot view images or PDFs"));
        for sentence in [images_only, pdfs_only, text_only] {
            assert_ne!(sentence, READ_FILE_MEDIA_SENTENCE);
            assert!(sentence.contains("[label](media:handle)"), "{sentence}");
        }
    }

    #[test]
    fn built_in_tool_names_are_valid_tool_names() {
        for tool in [
            BuiltinTool::environment_canonical(BuiltinToolOperation::ReadFile),
            BuiltinTool::environment_canonical(BuiltinToolOperation::WriteFile),
            BuiltinTool::environment_canonical(BuiltinToolOperation::EditFile),
            BuiltinTool::environment_canonical(BuiltinToolOperation::ApplyPatch),
            BuiltinTool::environment_canonical(BuiltinToolOperation::Grep),
            BuiltinTool::environment_canonical(BuiltinToolOperation::Glob),
            BuiltinTool::environment_canonical(BuiltinToolOperation::ListDir),
            BuiltinTool::environment_canonical(BuiltinToolOperation::RunProcess),
            BuiltinTool::environment_canonical(BuiltinToolOperation::ContinueProcess),
        ] {
            assert_eq!(tool.name(&target()).as_str(), tool.name_str());
        }
    }

    #[test]
    fn commands_start_side_by_side_and_only_a_start_may_be_repeated() {
        for surface in SURFACES {
            let start = BuiltinTool::environment(BuiltinToolOperation::RunProcess, surface);
            assert_eq!(start.parallelism(), ToolParallelism::ParallelSafe);
            assert_eq!(
                start.execution_spec(),
                ToolExecutionSpec::new(ToolExecutionClass::Process, true)
            );
            for later in
                BuiltinTool::environment(BuiltinToolOperation::ContinueProcess, surface).variants()
            {
                assert_eq!(later.parallelism(), ToolParallelism::Exclusive);
                assert_eq!(
                    later.execution_spec(),
                    ToolExecutionSpec::new(ToolExecutionClass::Process, false)
                );
            }
        }
    }

    #[test]
    fn command_descriptions_say_what_happens_to_a_running_command() {
        for surface in SURFACES {
            for one_shot in [false, true] {
                let start = BuiltinTool::environment(BuiltinToolOperation::RunProcess, surface)
                    .with_one_shot(one_shot);
                let description = start.description(false).unwrap();
                assert_eq!(
                    description,
                    start.description(true).unwrap(),
                    "the scope of the file tools does not hold for commands"
                );
                assert!(
                    description.contains(shared::SAME_TIME_SENTENCE),
                    "{description}"
                );
                for word in ["promise", "detach"] {
                    assert_eq!(
                        description.contains(word),
                        !one_shot,
                        "{word}, one_shot={one_shot}: {description}"
                    );
                }
                assert!(description.contains("Operates only in this session's environment"));
            }
            for later in
                BuiltinTool::environment(BuiltinToolOperation::ContinueProcess, surface).variants()
            {
                let description = later.description(false).unwrap();
                assert!(
                    description.contains("on the environment where it was started"),
                    "{description}"
                );
                assert!(!description.contains("Operates only"), "{description}");
            }
        }
    }

    #[test]
    fn the_canonical_surface_presents_commands_like_codex() {
        for operation in [
            BuiltinToolOperation::RunProcess,
            BuiltinToolOperation::ContinueProcess,
        ] {
            for one_shot in [false, true] {
                let canonical =
                    BuiltinTool::environment_canonical(operation).with_one_shot(one_shot);
                assert_eq!(
                    canonical.definition(&target(), false).unwrap(),
                    canonical
                        .with_surface(BuiltinToolSurface::CodexLike)
                        .definition(&target(), false)
                        .unwrap()
                );
            }
        }
    }

    #[test]
    fn definition_renders_description_and_schema_directly() {
        let definition = BuiltinTool::environment_canonical(BuiltinToolOperation::ReadFile)
            .definition(&target(), true)
            .expect("definition");
        assert!(
            definition
                .description
                .as_deref()
                .unwrap()
                .contains("configured filesystem scope")
        );
        assert!(definition.input_schema["properties"].get("path").is_some());
    }

    #[test]
    fn process_tools_use_stable_environment_logical_ids_on_every_surface() {
        for surface in [
            BuiltinToolSurface::Canonical,
            BuiltinToolSurface::CodexLike,
            BuiltinToolSurface::ClaudeCodeLike,
        ] {
            let run = BuiltinTool::environment(BuiltinToolOperation::RunProcess, surface);
            assert_eq!(run.domain(), BuiltinToolDomain::Environment);
            assert_eq!(run.logical_id(), "env.run_process");
            let cont = BuiltinTool::environment(BuiltinToolOperation::ContinueProcess, surface);
            assert_eq!(cont.logical_id(), "env.continue_process");
        }
        for retired in ["env.write_process_stdin", "env.job_submit", "env.job_run"] {
            assert!(BuiltinTool::from_logical_id(retired).is_none(), "{retired}");
        }
    }

    #[test]
    fn surface_names_for_process_tools() {
        let names = |surface| {
            BuiltinTool::environment(BuiltinToolOperation::ContinueProcess, surface)
                .variants()
                .into_iter()
                .map(|tool| tool.name_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            BuiltinTool::environment(
                BuiltinToolOperation::RunProcess,
                BuiltinToolSurface::Canonical
            )
            .name_str(),
            "exec_command"
        );
        assert_eq!(
            BuiltinTool::environment(
                BuiltinToolOperation::RunProcess,
                BuiltinToolSurface::CodexLike
            )
            .name_str(),
            "exec_command"
        );
        assert_eq!(
            BuiltinTool::environment(
                BuiltinToolOperation::RunProcess,
                BuiltinToolSurface::ClaudeCodeLike
            )
            .name_str(),
            "Bash"
        );
        assert_eq!(names(BuiltinToolSurface::Canonical), ["write_stdin"]);
        assert_eq!(names(BuiltinToolSurface::CodexLike), ["write_stdin"]);
        assert_eq!(
            names(BuiltinToolSurface::ClaudeCodeLike),
            ["BashOutput", "KillShell"]
        );
    }

    #[test]
    fn bindings_round_trip_surface_variant_and_one_shot_policy() {
        let target = target();
        let kill = BuiltinTool::environment(
            BuiltinToolOperation::ContinueProcess,
            BuiltinToolSurface::ClaudeCodeLike,
        )
        .kill_variant();
        let binding = kill.binding(&target);
        assert_eq!(binding.tool_name.as_str(), "KillShell");
        assert_eq!(binding.adapter_id.as_deref(), Some("claude"));
        let resolved = BuiltinTool::from_binding(
            &binding.logical_id,
            binding.adapter_id.as_deref(),
            binding.tool_name.as_str(),
        )
        .expect("binding resolves");
        assert_eq!(resolved, kill);
        assert_eq!(resolved.variant(), BuiltinToolVariant::Kill);

        let one_shot = BuiltinTool::environment(
            BuiltinToolOperation::RunProcess,
            BuiltinToolSurface::CodexLike,
        )
        .with_one_shot(true);
        let binding = one_shot.binding(&target);
        assert_eq!(binding.adapter_id.as_deref(), Some("codex-oneshot"));
        let resolved = BuiltinTool::from_binding(
            &binding.logical_id,
            binding.adapter_id.as_deref(),
            binding.tool_name.as_str(),
        )
        .expect("binding resolves");
        assert!(resolved.one_shot());
        assert_eq!(resolved.surface(), BuiltinToolSurface::CodexLike);
    }

    #[test]
    fn claude_code_like_surface_generates_claude_style_schema() {
        let tool = BuiltinTool::environment(
            BuiltinToolOperation::ReadFile,
            BuiltinToolSurface::ClaudeCodeLike,
        );

        assert_eq!(tool.name_str(), "Read");
        let bundle = tool.definition(&target(), false).expect("spec bundle");
        assert!(bundle.input_schema["properties"].get("file_path").is_some());
    }

    #[test]
    fn claude_code_like_surface_supports_list_dir_in_both_domains() {
        let vfs_tool = BuiltinTool::vfs(
            BuiltinToolOperation::ListDir,
            BuiltinToolSurface::ClaudeCodeLike,
        );
        let environment_tool = BuiltinTool::environment(
            BuiltinToolOperation::ListDir,
            BuiltinToolSurface::ClaudeCodeLike,
        );

        assert_eq!(vfs_tool.name_str(), "ListDir");
        assert_eq!(environment_tool.name_str(), "ListDir");
        for tool in [vfs_tool, environment_tool] {
            let bundle = tool.definition(&target(), false).expect("spec bundle");
            assert!(bundle.input_schema["properties"].get("path").is_some());
        }
    }

    #[test]
    fn patch_descriptions_follow_the_surface_and_preserve_schema_and_scope() {
        for (id, boundary) in [
            ("env.apply_patch", MACHINE_FILES_SENTENCE),
            ("vfs.apply_patch", WORKSPACE_FILES_SENTENCE),
        ] {
            let tool = BuiltinTool::from_logical_id(id).unwrap();
            for scoped_paths in [false, true] {
                let canonical = tool.definition(&target(), scoped_paths).unwrap();
                let codex = tool
                    .with_surface(BuiltinToolSurface::CodexLike)
                    .definition(&target(), scoped_paths)
                    .unwrap();
                assert_eq!(canonical.input_schema, codex.input_schema);
                let canonical = canonical.description.unwrap();
                let codex = codex.description.unwrap();
                assert!(canonical.contains("Example patch text:\n*** Begin Patch"));
                assert!(codex.starts_with("Apply a patch to create, edit, delete, or move files."));
                assert!(codex.contains("JSON `patch` argument"));
                assert!(codex.contains("`*** Begin Patch`"));
                assert!(codex.contains("`*** End Patch`"));
                assert!(!codex.contains("Example patch text"));
                for description in [&canonical, &codex] {
                    assert_eq!(
                        description.contains("configured filesystem scope"),
                        scoped_paths
                    );
                    assert!(description.ends_with(boundary));
                }
            }
        }
    }

    #[test]
    fn claude_code_like_surface_rejects_unmapped_operations() {
        let tool = BuiltinTool::environment(
            BuiltinToolOperation::ApplyPatch,
            BuiltinToolSurface::ClaudeCodeLike,
        );

        assert!(matches!(
            tool.definition(&target(), false),
            Err(ToolError::UnsupportedCapability { .. })
        ));
    }

    #[test]
    fn canonical_args_default_model_omitted_convenience_fields() {
        let list: ListDirArgs = decode_args(json!({})).expect("list args");
        assert_eq!(list.path, None);

        let grep: GrepArgs = decode_args(json!({ "pattern": "struct Foo" })).expect("grep args");
        assert!(!grep.case_sensitive);

        let edit: EditFileArgs = decode_args(json!({
            "path": "src/lib.rs",
            "old_string": "before",
            "new_string": "after"
        }))
        .expect("edit args");
        assert!(!edit.replace_all);
    }
}
