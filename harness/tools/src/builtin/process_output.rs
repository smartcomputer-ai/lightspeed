//! Structured process results for tools, independent of the raw process protocol.

use harness::{BlobRef, PromiseSource, promise_create_effect, promise_settle_effect};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    environment::{
        EnvironmentToolContext,
        process::{LeftoverProcess, ProcessHandle, ProcessOutput, ProcessStatus, StreamOutput},
        variables::MissingVariable,
    },
    error::ToolResult,
    runtime::{ToolInvocationOutput, encode_output},
};

use super::{
    BuiltinToolOperation,
    shared::{ProcessPresentation, process_visible_output},
};

/// Each stream contains UTF-8 text, or lossless bytes when UTF-8 decoding fails.
/// Exactly one representation is present per stream; empty output is a string.
#[derive(Serialize, Deserialize, JsonSchema)]
#[schemars(extend("allOf" = [
    {"oneOf": [{"required": ["stdout"]}, {"required": ["stdout_bytes"]}]},
    {"oneOf": [{"required": ["stderr"]}, {"required": ["stderr_bytes"]}]}
]))]
pub(super) struct ProcessToolOutput {
    status: ProcessStatus,
    /// Present while the command is still running. Await it for the result, or use it
    /// to read on, type, stop or detach.
    promise: Option<ProcessHandle>,
    /// OS pid of the root process, which is also its process group id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
    /// UTF-8 stdout. Absent when stdout_bytes is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    stdout: Option<String>,
    /// Raw stdout, present only when the retained output is not valid UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<u8>")]
    stdout_bytes: Option<Vec<u8>>,
    /// UTF-8 stderr. Absent when stderr_bytes is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    stderr: Option<String>,
    /// Raw stderr, present only when the retained output is not valid UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<u8>")]
    stderr_bytes: Option<Vec<u8>>,
    /// Bytes dropped from the middle of the output because more was
    /// produced than the environment retains between reads.
    #[serde(default, skip_serializing_if = "is_zero")]
    omitted_bytes: u64,
    /// Byte offset in retained stdout before which omitted_bytes were dropped.
    /// This is a UTF-8 byte offset even when stdout is a string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stdout_omitted_at: Option<usize>,
    /// Byte offset in retained stderr before which omitted_bytes were dropped.
    /// This is a UTF-8 byte offset even when stderr is a string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stderr_omitted_at: Option<usize>,
    /// Processes still running in the command's group after it exited.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    leftover_processes: Vec<LeftoverProcess>,
    /// Variables of the environment the command was started without. Only in
    /// the result of the start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    missing_variables: Vec<MissingVariable>,
    /// What to know about the folders of connected workspaces, such as files that
    /// were replaced by a newer version. Only in the result of the start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    workspace_notices: Vec<String>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn decode_stream(bytes: Vec<u8>) -> (Option<String>, Option<Vec<u8>>) {
    match String::from_utf8(bytes) {
        Ok(text) => (Some(text), None),
        Err(error) => (None, Some(error.into_bytes())),
    }
}

impl From<ProcessOutput> for ProcessToolOutput {
    fn from(output: ProcessOutput) -> Self {
        let (stdout, stdout_bytes) = decode_stream(output.stdout.bytes);
        let (stderr, stderr_bytes) = decode_stream(output.stderr.bytes);
        Self {
            status: output.status,
            promise: output.handle,
            pid: output.pid,
            exit_code: output.exit_code,
            failure: output.failure,
            stdout,
            stdout_bytes,
            stderr,
            stderr_bytes,
            omitted_bytes: output.omitted_bytes,
            stdout_omitted_at: output.stdout.omitted_at,
            stderr_omitted_at: output.stderr.omitted_at,
            leftover_processes: output.leftover_processes,
            missing_variables: output.missing_variables,
            workspace_notices: output.workspace_notices,
        }
    }
}

impl From<ProcessToolOutput> for ProcessOutput {
    fn from(output: ProcessToolOutput) -> Self {
        let stream = |text: Option<String>, bytes: Option<Vec<u8>>, omitted_at| StreamOutput {
            bytes: text.map(String::into_bytes).or(bytes).unwrap_or_default(),
            omitted_at,
        };
        Self {
            status: output.status,
            handle: output.promise,
            pid: output.pid,
            exit_code: output.exit_code,
            failure: output.failure,
            stdout: stream(output.stdout, output.stdout_bytes, output.stdout_omitted_at),
            stderr: stream(output.stderr, output.stderr_bytes, output.stderr_omitted_at),
            omitted_bytes: output.omitted_bytes,
            leftover_processes: output.leftover_processes,
            missing_variables: output.missing_variables,
            workspace_notices: output.workspace_notices,
        }
    }
}

pub(super) fn encode_process_output(
    output: ProcessOutput,
    presentation: ProcessPresentation,
) -> ToolResult<ToolInvocationOutput> {
    let visible = process_visible_output(&output, presentation);
    encode_output(&ProcessToolOutput::from(output), visible)
}

/// The result of a call that started or continued a command. The model only ever
/// sees the command's promise: a start that leaves it running creates the promise, and
/// a later call that sees its end settles it.
pub(super) fn encode_command_output(
    ctx: &EnvironmentToolContext,
    operation: BuiltinToolOperation,
    command_text: &str,
    mut output: ProcessOutput,
    presentation: ProcessPresentation,
) -> ToolResult<ToolInvocationOutput> {
    let running = output.status == ProcessStatus::Running;
    let starts = operation == BuiltinToolOperation::RunProcess;
    let Some(command) = &ctx.command else {
        return encode_process_output(output, presentation);
    };
    if running {
        output.handle = Some(ProcessHandle::new(command.promise_id.as_str()));
    }
    let summary = command_summary(&output);
    let mut encoded = encode_process_output(output, presentation)?;
    match (starts, running) {
        (true, true) => {
            let environment_id = ctx
                .environment_id
                .as_deref()
                .and_then(|id| harness::EnvironmentId::try_new(id).ok())
                .ok_or_else(|| crate::error::ToolError::InvalidRequest {
                    message: "a running command needs the environment it runs on".to_owned(),
                })?;
            encoded.effects.push(promise_create_effect(
                &command.promise_id,
                &PromiseSource::Process {
                    environment_id,
                    process_id: command.process_id.clone(),
                    command: command_label(command_text),
                },
                None,
            ));
        }
        (false, false) => {
            let payload = serde_json::to_vec(&encoded.output_json).map_err(|error| {
                crate::error::ToolError::InvalidRequest {
                    message: format!("failed to encode tool output: {error}"),
                }
            })?;
            encoded.effects.push(promise_settle_effect(
                &command.promise_id,
                BlobRef::from_bytes(&payload),
                summary,
            ));
        }
        (true, false) | (false, true) => {}
    }
    Ok(encoded)
}

/// Longest command text kept with a promise.
const MAX_COMMAND_LABEL_CHARS: usize = 80;

/// The start of a command on one line, to recognize it by.
fn command_label(command: &str) -> String {
    let mut words = String::new();
    for word in command.split_whitespace() {
        if !words.is_empty() {
            words.push(' ');
        }
        words.push_str(word);
        if words.chars().count() > MAX_COMMAND_LABEL_CHARS {
            let mut label = words
                .chars()
                .take(MAX_COMMAND_LABEL_CHARS - 1)
                .collect::<String>();
            label.push('…');
            return label.replace(['`', '\0'], " ");
        }
    }
    words.replace(['`', '\0'], " ")
}

/// How a command ended, as words that follow its name.
pub fn command_summary(output: &ProcessOutput) -> String {
    match (output.status, output.exit_code, &output.failure) {
        (ProcessStatus::Running, _, _) => "is still running".to_owned(),
        (ProcessStatus::TimedOut, _, _) => "timed out".to_owned(),
        (ProcessStatus::Killed, _, _) => "was stopped".to_owned(),
        (_, Some(code), _) => format!("finished with exit code {code}"),
        (_, None, Some(failure)) => format!("failed: {failure}"),
        (_, None, None) => "failed".to_owned(),
    }
}

/// The stored result of a command that ended.
pub fn command_payload(output: ProcessOutput) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&ProcessToolOutput::from(output))
}

/// The text of a stored result, as the command tools show it. `None` when `payload`
/// is not the result of a command.
pub fn command_payload_text(payload: &[u8]) -> Option<String> {
    let output = serde_json::from_slice::<ProcessToolOutput>(payload).ok()?;
    Some(process_visible_output(
        &output.into(),
        ProcessPresentation::Finished,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::process::StreamOutput;
    use serde_json::json;

    fn running(stdout: &[u8]) -> ProcessOutput {
        ProcessOutput {
            status: ProcessStatus::Running,
            handle: Some(ProcessHandle::new("cmd-1")),
            exit_code: None,
            ..output(stdout, b"")
        }
    }

    fn output(stdout: &[u8], stderr: &[u8]) -> ProcessOutput {
        ProcessOutput {
            status: ProcessStatus::Succeeded,
            handle: None,
            pid: None,
            exit_code: Some(0),
            failure: None,
            stdout: StreamOutput {
                bytes: stdout.to_vec(),
                omitted_at: None,
            },
            stderr: StreamOutput {
                bytes: stderr.to_vec(),
                omitted_at: None,
            },
            omitted_bytes: 0,
            leftover_processes: Vec::new(),
            missing_variables: Vec::new(),
            workspace_notices: Vec::new(),
        }
    }

    #[test]
    fn streams_decode_independently_and_losslessly() {
        let streams: &[(&[u8], Option<&str>)] = &[
            (b"", Some("")),
            ("héllo 🌍\n".as_bytes(), Some("héllo 🌍\n")),
            (b"a\0b", Some("a\0b")),
            (&[255, 254, 0], None),
            (&[0xe2, 0x82], None), // A UTF-8 sequence split by a read or truncation.
        ];
        for (stdout, stdout_text) in streams {
            for (stderr, stderr_text) in streams {
                let result =
                    encode_process_output(output(stdout, stderr), ProcessPresentation::Finished)
                        .expect("encode process result");
                let mut expected = json!({"status": "succeeded", "promise": null, "exit_code": 0});
                for (name, bytes, text) in [
                    ("stdout", stdout, stdout_text),
                    ("stderr", stderr, stderr_text),
                ] {
                    if let Some(text) = text {
                        expected[name] = json!(text);
                    } else {
                        expected[format!("{name}_bytes")] = json!(bytes);
                    }
                }
                assert_eq!(result.output_json, expected);
            }
        }
    }

    #[test]
    fn metadata_preserves_byte_offsets_and_failed_process_details() {
        let mut raw = output("étail".as_bytes(), &[255, 254, 0]);
        raw.status = ProcessStatus::Failed;
        raw.handle = Some(ProcessHandle::new("promise_1"));
        raw.pid = Some(11);
        raw.exit_code = Some(2);
        raw.failure = Some("failed".into());
        raw.omitted_bytes = 4096;
        raw.stdout.omitted_at = Some(2);
        raw.stderr.omitted_at = Some(1);
        raw.leftover_processes.push(LeftoverProcess {
            pid: 12,
            command: "child".into(),
        });
        raw.missing_variables
            .push(MissingVariable::new("KEY", "credential key was revoked"));
        let result = encode_process_output(raw, ProcessPresentation::Finished).unwrap();
        assert_eq!(
            result.output_json,
            json!({
                "status": "failed", "promise": "promise_1", "pid": 11, "exit_code": 2,
                "failure": "failed", "stdout": "étail", "stderr_bytes": [255, 254, 0],
                "omitted_bytes": 4096, "stdout_omitted_at": 2, "stderr_omitted_at": 1,
                "leftover_processes": [{"pid": 12, "command": "child"}],
                "missing_variables": [{"name": "KEY", "reason": "credential key was revoked"}],
            })
        );
        assert_eq!(
            result.model_visible_text,
            "[Started without KEY: credential key was revoked.]\né\n[omitted 4096 bytes]\ntail\n�\n[omitted 4096 bytes]\n�\0\n[exited with code 2]\n[note: 1 process is still running after the command exited: pid 12 `child`. It keeps running until you stop it or the environment is closed or powered down.]"
        );
    }

    fn context(command: bool) -> EnvironmentToolContext {
        let mut ctx = EnvironmentToolContext::new(
            None,
            std::sync::Arc::new(harness::storage::InMemoryBlobStore::new()),
        )
        .with_environment_id("env-1");
        ctx.command = command.then(|| crate::environment::CommandCall {
            process_id: "cmd-1".to_owned(),
            promise_id: harness::PromiseId::from_number(7),
        });
        ctx
    }

    fn encode(
        ctx: &EnvironmentToolContext,
        operation: BuiltinToolOperation,
        output: ProcessOutput,
    ) -> ToolInvocationOutput {
        encode_command_output(
            ctx,
            operation,
            "npm  run\n\tbuild `x`",
            output,
            ProcessPresentation::ClaudeBash,
        )
        .expect("encode command output")
    }

    #[test]
    fn only_a_start_that_leaves_its_command_running_creates_a_promise() {
        let ctx = context(true);
        let started = encode(&ctx, BuiltinToolOperation::RunProcess, running(b"building"));
        assert_eq!(started.output_json["promise"], "promise_7");
        assert!(started.model_visible_text.contains("promise_7"));
        assert!(!started.model_visible_text.contains("cmd-1"));
        assert_eq!(
            started.effects,
            [promise_create_effect(
                &harness::PromiseId::from_number(7),
                &PromiseSource::Process {
                    environment_id: harness::EnvironmentId::new("env-1"),
                    process_id: "cmd-1".to_owned(),
                    command: "npm run build  x ".to_owned(),
                },
                None,
            )]
        );

        let finished = encode(&ctx, BuiltinToolOperation::RunProcess, output(b"ok", b""));
        assert_eq!(finished.output_json["promise"], serde_json::Value::Null);
        assert!(finished.effects.is_empty(), "it never needed a promise");

        let read = encode(
            &ctx,
            BuiltinToolOperation::ContinueProcess,
            running(b"more"),
        );
        assert_eq!(read.output_json["promise"], "promise_7");
        assert!(read.effects.is_empty(), "the promise is already there");
    }

    #[test]
    fn a_later_call_that_sees_the_end_settles_the_promise_with_what_it_returned() {
        let ended = encode(
            &context(true),
            BuiltinToolOperation::ContinueProcess,
            ProcessOutput {
                status: ProcessStatus::Failed,
                exit_code: Some(3),
                ..output(b"", b"boom")
            },
        );
        assert_eq!(
            ended.effects,
            [promise_settle_effect(
                &harness::PromiseId::from_number(7),
                BlobRef::from_bytes(&serde_json::to_vec(&ended.output_json).unwrap()),
                "finished with exit code 3".to_owned(),
            )]
        );
    }

    #[test]
    fn without_a_session_the_machines_own_name_is_shown_and_nothing_is_promised() {
        for operation in [
            BuiltinToolOperation::RunProcess,
            BuiltinToolOperation::ContinueProcess,
        ] {
            for result in [running(b""), output(b"", b"")] {
                let handle = result.handle.clone();
                let encoded = encode(&context(false), operation, result);
                assert_eq!(encoded.output_json["promise"], json!(handle));
                assert!(encoded.effects.is_empty(), "{operation:?}");
            }
        }
    }

    #[test]
    fn a_running_command_without_its_environment_is_refused() {
        let mut ctx = context(true);
        ctx.environment_id = None;
        let refused = encode_command_output(
            &ctx,
            BuiltinToolOperation::RunProcess,
            "make",
            running(b""),
            ProcessPresentation::ClaudeBash,
        );
        assert!(matches!(
            refused,
            Err(crate::error::ToolError::InvalidRequest { .. })
        ));
    }

    #[test]
    fn a_command_label_is_one_line_of_bounded_length() {
        let exact = "x".repeat(MAX_COMMAND_LABEL_CHARS);
        assert_eq!(command_label(&exact), exact);
        assert_eq!(command_label("cat <<EOF\nhi\nEOF\n"), "cat <<EOF hi EOF");
        assert_eq!(command_label("echo `date`\0"), "echo  date  ");
        for long in ["ü".repeat(200), "word ".repeat(50)] {
            let label = command_label(&long);
            assert_eq!(label.chars().count(), MAX_COMMAND_LABEL_CHARS);
            assert!(label.ends_with('…'), "{label}");
        }
    }

    #[test]
    fn a_stored_result_reads_like_the_command_tools_show_it() {
        let mut ended = output(b"line\n", &[255]);
        ended.status = ProcessStatus::Failed;
        ended.exit_code = Some(1);
        let payload = command_payload(ended.clone()).expect("payload");
        let direct = encode(
            &context(true),
            BuiltinToolOperation::ContinueProcess,
            ended.clone(),
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&payload).unwrap(),
            direct.output_json,
            "whoever sees the end first stores the same result"
        );
        assert_eq!(
            command_payload_text(&payload).as_deref(),
            Some("line\n\n\u{fffd}\n[exited with code 1]")
        );
        for other in [
            br#"{"agent":"reviewer","status":"completed"}"#.as_slice(),
            b"plain text",
        ] {
            assert_eq!(command_payload_text(other), None);
        }
    }

    #[test]
    fn summaries_follow_the_name_of_the_command() {
        let ended = |status, exit_code, failure: Option<&str>| {
            command_summary(&ProcessOutput {
                status,
                exit_code,
                failure: failure.map(str::to_owned),
                ..output(b"", b"")
            })
        };
        for (summary, expected) in [
            (
                ended(ProcessStatus::Succeeded, Some(0), None),
                "finished with exit code 0",
            ),
            (
                ended(ProcessStatus::Failed, Some(2), None),
                "finished with exit code 2",
            ),
            (ended(ProcessStatus::TimedOut, None, None), "timed out"),
            (ended(ProcessStatus::Killed, Some(143), None), "was stopped"),
            (
                ended(ProcessStatus::Failed, None, Some("killed by SIGSEGV")),
                "failed: killed by SIGSEGV",
            ),
            (ended(ProcessStatus::Failed, None, None), "failed"),
            (
                ended(ProcessStatus::Running, None, None),
                "is still running",
            ),
        ] {
            assert_eq!(summary, expected);
        }
    }
}
