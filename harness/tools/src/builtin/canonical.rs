//! Canonical Lightspeed built-in tool surface: the substrate presented
//! directly, with neutral names and descriptions written for a model that
//! has seen neither Codex nor Claude Code. Commands are the exception: most
//! models know them the way the Codex-like surface presents them.

use serde_json::Value;

use crate::{
    error::ToolResult,
    fs::tools::{
        invoke_apply_patch, invoke_edit_file, invoke_glob, invoke_grep, invoke_list_dir,
        invoke_read_file, invoke_write_file,
    },
    runtime::{ToolInvocationOutput, decode_args, encode_output},
};

use super::{
    BuiltinTool, BuiltinToolContext, BuiltinToolOperation, READ_FILE_MEDIA_SENTENCE, codex,
    shared::{
        boolean, nullable_integer, nullable_string, object, string, visible_with_search_stop,
    },
};

pub(super) fn description(tool: BuiltinTool, scoped_paths: bool) -> String {
    let path_guidance = if scoped_paths {
        " Paths are resolved within the configured filesystem scope."
    } else {
        ""
    };
    let text = match tool.operation() {
        BuiltinToolOperation::Reference => {
            "Get a reference to a file as it is now, without showing you its content. Works for binary files and for files of any size, not for directories. Use [label](file:handle) to link the file for the user, or ![description](file:handle) to display an image inline, using the returned handle. Pass the handle as content_ref to write the same content to another file. Subagents can also include the link in their final answer to pass the file to their parent."
        }
        BuiltinToolOperation::ReadFile => {
            return format!(
                "Read a UTF-8 file with optional 1-based line offset and line limit. {READ_FILE_MEDIA_SENTENCE}{path_guidance}"
            );
        }
        BuiltinToolOperation::WriteFile => {
            "Write a complete file, creating parent directories when needed. Provide exactly one of content (UTF-8 text) or content_ref (a full blob reference, recorded handle, or content descriptor). References preserve exact binary bytes."
        }
        BuiltinToolOperation::EditFile => {
            "Replace exact text in a UTF-8 file. Multiple matches require replace_all=true."
        }
        BuiltinToolOperation::ApplyPatch => {
            r#"Create, edit, delete, or move files using a text patch. Pass the patch text in the JSON `patch` argument.
Start with `*** Begin Patch` and finish with `*** End Patch`. Between them, use one or more file operations:
- `*** Add File: path`: prefix every new content line with `+`.
- `*** Delete File: path`: no content lines follow.
- `*** Update File: path`: start each change with `@@` (no numeric line ranges). Prefix unchanged context lines with a space, removed lines with `-`, and added lines with `+`. Include enough context to locate the change uniquely.
- To move an updated file, put `*** Move to: new_path` immediately after its Update File line.
Read existing content before editing. Do not include Markdown fences or standard diff headers in the patch. Nothing changes if a hunk does not apply.
Example patch text:
*** Begin Patch
*** Update File: src/example.py
@@
 def greeting():
-    return "Hello"
+    return "Hello, world!"
*** End Patch

"#
        }
        BuiltinToolOperation::Grep => "Search UTF-8 files recursively with a regular expression.",
        BuiltinToolOperation::Glob => "Find files recursively with a glob pattern.",
        BuiltinToolOperation::ListDir => "List one directory.",
        BuiltinToolOperation::RunProcess | BuiltinToolOperation::ContinueProcess => {
            return codex::description(tool, scoped_paths);
        }
    };
    format!("{text}{path_guidance}")
}

/// Only the folders of a machine can be those of a connected workspace.
pub(super) fn with_revision(tool: BuiltinTool, mut schema: Value) -> Value {
    if tool.domain() == super::BuiltinToolDomain::Environment {
        schema["properties"]["revision"] = nullable_integer(
            "Read the file as it was in this revision of its workspace. Only in the folder of a connected workspace.",
        );
    }
    schema
}

pub(super) fn input_schema(tool: BuiltinTool) -> Value {
    match tool.operation() {
        BuiltinToolOperation::Reference => {
            object([("path", string("Path of the file."))], ["path"])
        }
        BuiltinToolOperation::ReadFile => with_revision(
            tool,
            object(
                [
                    ("path", string("File path to read.")),
                    (
                        "offset",
                        nullable_integer("1-based line number to start at."),
                    ),
                    (
                        "limit",
                        nullable_integer("Maximum number of lines to return."),
                    ),
                ],
                ["path"],
            ),
        ),
        BuiltinToolOperation::WriteFile => write_file_schema("path"),
        BuiltinToolOperation::EditFile => object(
            [
                ("path", string("File path to edit.")),
                ("old_string", string("Exact text to replace.")),
                ("new_string", string("Replacement text.")),
                (
                    "replace_all",
                    boolean(
                        "Replace all matches instead of requiring one match. Defaults to false.",
                    ),
                ),
            ],
            ["path", "old_string", "new_string"],
        ),
        BuiltinToolOperation::ApplyPatch => object(
            [(
                "patch",
                string("Full apply_patch text, including begin and end markers."),
            )],
            ["patch"],
        ),
        BuiltinToolOperation::Grep => object(
            [
                ("pattern", string("Regular expression to search for.")),
                ("path", nullable_string("Directory path to search from.")),
                (
                    "include",
                    nullable_string("Optional glob for files to include."),
                ),
                (
                    "case_sensitive",
                    boolean("Whether the regex is case-sensitive. Defaults to false."),
                ),
                (
                    "max_depth",
                    nullable_integer("Optional maximum directory depth."),
                ),
                (
                    "limit",
                    nullable_integer("Maximum number of matching lines."),
                ),
            ],
            ["pattern"],
        ),
        BuiltinToolOperation::Glob => object(
            [
                ("pattern", string("Glob pattern to match files.")),
                ("path", nullable_string("Directory path to search from.")),
                (
                    "max_depth",
                    nullable_integer("Optional maximum directory depth."),
                ),
                (
                    "limit",
                    nullable_integer("Maximum number of matching files."),
                ),
            ],
            ["pattern"],
        ),
        BuiltinToolOperation::ListDir => object(
            [(
                "path",
                string(
                    "Directory path to list. Defaults to the workspace root, or the working directory in a Windows environment.",
                ),
            )],
            [],
        ),
        BuiltinToolOperation::RunProcess | BuiltinToolOperation::ContinueProcess => {
            codex::input_schema(tool)
        }
    }
}

pub(super) async fn invoke_json(
    tool: BuiltinTool,
    ctx: BuiltinToolContext<'_>,
    arguments: Value,
) -> ToolResult<ToolInvocationOutput> {
    match tool.operation() {
        BuiltinToolOperation::Reference => {
            crate::attachments::invoke_reference(ctx, arguments).await
        }
        BuiltinToolOperation::ReadFile => {
            let fs_ctx = ctx.filesystem()?;
            let result = invoke_read_file(fs_ctx, decode_args(arguments)?).await?;
            let media = result.media_outputs();
            encode_output(&result, result.line_numbered_text.clone())
                .map(|output| output.with_media(media))
        }
        BuiltinToolOperation::WriteFile => {
            let result = invoke_write_file(ctx.filesystem()?, decode_args(arguments)?).await?;
            let visible = format!(
                "Wrote {} bytes to {}",
                result.bytes_written, result.resolved_path
            );
            encode_output(&result, visible)
        }
        BuiltinToolOperation::EditFile => {
            let fs_ctx = ctx.filesystem()?;
            let result = invoke_edit_file(fs_ctx, decode_args(arguments)?).await?;
            let visible = format!(
                "Replaced {} match(es) in {}",
                result.replacements, result.resolved_path
            );
            encode_output(&result, visible)
        }
        BuiltinToolOperation::ApplyPatch => {
            let fs_ctx = ctx.filesystem()?;
            let result = invoke_apply_patch(fs_ctx, decode_args(arguments)?).await?;
            encode_output(&result, result.output.clone())
        }
        BuiltinToolOperation::Grep => {
            let fs_ctx = ctx.filesystem()?;
            let result = invoke_grep(fs_ctx, decode_args(arguments)?).await?;
            let visible = result
                .matches
                .iter()
                .map(|m| format!("{}:{}:{}", m.path, m.line_number, m.line))
                .collect::<Vec<_>>()
                .join("\n");
            encode_output(&result, visible_with_search_stop(visible, result.stopped))
        }
        BuiltinToolOperation::Glob => {
            let fs_ctx = ctx.filesystem()?;
            let result = invoke_glob(fs_ctx, decode_args(arguments)?).await?;
            let visible = result
                .matches
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            encode_output(&result, visible_with_search_stop(visible, result.stopped))
        }
        BuiltinToolOperation::ListDir => {
            let fs_ctx = ctx.filesystem()?;
            let result = invoke_list_dir(fs_ctx, decode_args(arguments)?).await?;
            let visible = result
                .entries
                .iter()
                .map(|entry| {
                    let suffix = if entry.is_directory { "/" } else { "" };
                    format!("{}{suffix}", entry.file_name)
                })
                .collect::<Vec<_>>()
                .join("\n");
            encode_output(&result, visible)
        }
        BuiltinToolOperation::RunProcess | BuiltinToolOperation::ContinueProcess => {
            codex::invoke_command(tool, ctx, arguments).await
        }
    }
}

pub(super) fn write_file_schema(path_field: &'static str) -> Value {
    // Anthropic rejects top-level schema combinators. The description guides
    // input selection; WriteFileArgs::validate enforces exactly one source.
    object(
        [
            (path_field, string("File path to write.")),
            (
                "content",
                string("Full UTF-8 file content; mutually exclusive with content_ref."),
            ),
            ("content_ref", crate::blobs::reference_schema()),
        ],
        [path_field],
    )
}
