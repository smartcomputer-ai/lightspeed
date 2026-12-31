//! Model contract and admission metadata for composed JavaScript tool calls.

use harness::{
    BlobRef, CodeModeLimits,
    storage::{BlobStore, BlobStoreError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    ToolError, ToolResult,
    content::{ContentReference, resolve_content},
};

pub const CODE_EXECUTE_TOOL_NAME: &str = "code_execute";
pub const CODE_EXECUTE_WORKFLOW_TOOL_ID: &str = "code-execute";
pub const CODE_EXECUTE_WORKFLOW_SEMANTIC_TYPE: &str = "lightspeed.code.execute.v1";
pub const CODE_EXECUTION_WORKFLOW_TYPE: &str = "CodeExecutionWorkflow";
pub const CODE_EXECUTION_OVERHEAD_MS: u64 = 240_000;
pub const CODE_EXECUTION_DEADLINE_CEILING_MS: u64 =
    harness::CODE_MODE_TIMEOUT_CEILING_MS + CODE_EXECUTION_OVERHEAD_MS;

pub fn is_code_execution_binding(tool_id: &str, semantic_type: &str) -> bool {
    tool_id == CODE_EXECUTE_WORKFLOW_TOOL_ID && semantic_type == CODE_EXECUTE_WORKFLOW_SEMANTIC_TYPE
}

/// JavaScript is an async function body, given as `code` or stored. Options only
/// narrow the session grant; routing identities are host-owned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeExecuteArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<ContentReference>,
    /// `null` is a value of its own, unlike a missing field.
    #[serde(
        default,
        deserialize_with = "crate::runtime::present_json",
        skip_serializing_if = "Option::is_none"
    )]
    pub args: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// What an execution runs: stored, and within the limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmittedScript {
    pub source_ref: BlobRef,
    pub args_ref: Option<BlobRef>,
    pub limits: CodeModeLimits,
}

impl CodeExecuteArgs {
    /// Refuses what can't run, and stores the script and its `args`.
    pub async fn admit(
        self,
        blobs: &dyn BlobStore,
        granted: CodeModeLimits,
    ) -> ToolResult<AdmittedScript> {
        let limits = self.effective_limits(granted)?;
        let args = self
            .args
            .map(|args| serde_json::to_vec(&args).expect("a JSON value serializes"));
        if let Some(args) = &args
            && args.len() as u64 > limits.max_request_bytes
        {
            return Err(invalid(format!(
                "args has {} bytes, but at most {} are allowed. Store large data and pass its reference",
                args.len(),
                limits.max_request_bytes
            )));
        }
        let source_ref = match (self.code, self.reference) {
            (Some(code), None) => {
                check_source("code", code.as_bytes(), limits.max_source_bytes)?;
                blobs.put_bytes(code.into_bytes()).await?
            }
            (None, Some(script)) => stored_script(blobs, &script, limits.max_source_bytes).await?,
            _ => return Err(invalid("provide exactly one of code or ref")),
        };
        let args_ref = match args {
            Some(args) => Some(blobs.put_bytes(args).await?),
            None => None,
        };
        Ok(AdmittedScript {
            source_ref,
            args_ref,
            limits,
        })
    }

    fn effective_limits(&self, granted: CodeModeLimits) -> ToolResult<CodeModeLimits> {
        granted
            .validate()
            .map_err(|error| ToolError::InvalidRequest {
                message: error.to_string(),
            })?;
        let timeout_ms = self.timeout_ms.unwrap_or(granted.timeout_ms);
        if timeout_ms == 0 || timeout_ms > granted.timeout_ms {
            return Err(ToolError::InvalidRequest {
                message: format!("timeout_ms must be between 1 and {}", granted.timeout_ms),
            });
        }
        Ok(CodeModeLimits {
            timeout_ms,
            ..granted
        })
    }
}

/// Finds a stored script. An error says that `ref` is wrong, except when the store
/// itself fails and another attempt may help.
async fn stored_script(
    blobs: &dyn BlobStore,
    script: &ContentReference,
    max_bytes: u64,
) -> ToolResult<BlobRef> {
    let content = resolve_content(blobs, script)
        .await
        .map_err(|error| match error {
            ToolError::BlobStore(error @ BlobStoreError::Store { .. }) => error.into(),
            ToolError::InvalidRequest { message } => invalid(format!("ref: {message}")),
            error => invalid(format!("ref: {error}")),
        })?;
    if content.byte_len > max_bytes {
        return Err(source_error("ref", max_bytes));
    }
    let source = blobs.read_bytes(&content.blob_ref).await?;
    check_source("ref", &source, max_bytes)?;
    Ok(content.blob_ref)
}

fn check_source(field: &str, source: &[u8], max_bytes: u64) -> ToolResult<()> {
    match std::str::from_utf8(source) {
        Ok(text) if !text.trim().is_empty() && source.len() as u64 <= max_bytes => Ok(()),
        _ => Err(source_error(field, max_bytes)),
    }
}

fn source_error(field: &str, max_bytes: u64) -> ToolError {
    invalid(format!(
        "{field} must be nonempty UTF-8 JavaScript of at most {max_bytes} bytes"
    ))
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidRequest {
        message: message.into(),
    }
}

/// Trusted facts pinned before starting the generic workflow invocation.
/// These are never accepted from script arguments and do not replace session
/// admission: the session resolves and authorizes each actual callable tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeExecutionContextV1 {
    pub version: u32,
    pub parent_session_id: String,
    pub parent_run_id: u64,
    pub source_ref: BlobRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_ref: Option<BlobRef>,
    pub limits: CodeModeLimits,
}

impl CodeExecutionContextV1 {
    pub const VERSION: u32 = 1;

    pub fn validate(&self) -> ToolResult<()> {
        if self.version != Self::VERSION || self.parent_session_id.trim().is_empty() {
            return Err(ToolError::InvalidRequest {
                message: "invalid code execution context version or parent identity".to_owned(),
            });
        }
        self.limits
            .validate()
            .map_err(|error| ToolError::InvalidRequest {
                message: error.to_string(),
            })?;
        Ok(())
    }
}

pub fn code_execute_tool_definition() -> ToolResult<crate::runtime::FunctionDefinition> {
    let mut reference = crate::blobs::reference_schema();
    reference["description"] = json!(
        "A stored script to run instead of code: script_ref of an earlier result, or the ref that file_reference or blob_put returned. It always means the same text, so take a new one after changing a file."
    );
    Ok(crate::runtime::FunctionDefinition::new(
        CODE_EXECUTE_TOOL_NAME,
        "Run a JavaScript async function body once: new code, or a stored script with ref. Call the session's granted tools with await tools.tool_name(arguments), or tools[\"tool_name\"](arguments); tool arguments and successful JSON values follow the ordinary tool contracts. JavaScript await waits for the call, not for work behind a returned promise ID. Use tools.await when available. If that work may take longer than the script, return its promise ID and await it afterwards. Use text(value) to show yourself a string or JSON, and await media(source) to show yourself an image or PDF, where source is a ref:..., a result that has ref, or {bytes, name?, media_type?}. return gives a final JSON value. Only what you select this way comes back. For a file that people can open, return its ref or store it with blob_put({text|json|bytes, name}), and link it in your answer. media uses blob_read, and blob_put for bytes, which count as calls. Failed calls reject with kind, message, and optional value. There is no filesystem, network, module loading, TypeScript, or recursive code_execute; external effects must use tools. Unawaited calls are cancelled when the script finishes. Failure reports retain completed tool outcomes and earlier selected output; completed side effects are not rolled back and the whole script is not retried.",
        json!({
            "type": "object",
            "properties": {
                "code": {"type": "string", "minLength": 1, "description": "JavaScript async function body; use await and return directly. Give either code or ref."},
                "ref": reference,
                "args": {"description": "Any JSON value, which the script reads as args. Default {}. Put here what changes between runs, so that the same script can run again."},
                "timeout_ms": {"type": "integer", "minimum": 1, "description": "Optional total attempt limit including input loading, interpreter capacity waits, JavaScript evaluation, and tool waits. It can only narrow the session's configured limit, and a larger value is refused, so omit it unless the script should stop sooner."}
            },
            "additionalProperties": false
        }),
    ).with_output_schema(code_execution_output_schema()))
}

/// Compact model output points to a detailed report containing canonical
/// per-call outcomes, so durable history does not inline every tool result.
pub fn code_execution_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": {"enum": ["succeeded", "failed", "cancelled", "interrupted"]},
            "output_available": {"type": "boolean", "description": "Whether a JavaScript receipt was retained. False means selected output may be missing after interruption, even when tool outcomes are known."},
            "output": {"type": "array", "items": {}, "description": "Selected output in emission order: text(value) as it is, and for media its ref, media_type and byte_len."},
            "media": {"type": "array", "items": {"type": "string"}, "description": "References of what media showed. You see the images and PDFs after this result."},
            "output_errors": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "selection_index": {"type":"integer", "minimum":0},
                        "kind": {"enum":["text", "media"]},
                        "request_id": {"type":"string"},
                        "message": {"type":"string"}
                    },
                    "required":["selection_index", "kind", "message"]
                },
                "description": "Output finalization errors, if any. Valid sibling selections remain available; inspect these before claiming an asset was delivered."
            },
            "return_value": {"description": "Final returned JSON value, or null."},
            "error": {"type": ["object", "null"], "description": "Script error kind and message, if any."},
            "interruption": {"description": "Workflow interruption when execution could not return normally."},
            "cleanup_error": {"type": ["string", "null"]},
            "report_unavailable": {"type": ["string", "null"]},
            "calls": {"type": "object", "description": "Counts of canonical per-tool outcomes by status."},
            "script_ref": {"type": "string", "description": "Reference of the script that ran, also if it failed. Pass it as ref to code_execute to run the script again, with the same or other args."},
            "report_ref": {"type": "string", "description": "Reference of the detailed report with the outcome of every call."}
        },
        "required": ["status", "output_available", "output", "return_value", "error", "report_ref"]
    })
}

#[cfg(test)]
mod tests {
    use harness::storage::InMemoryBlobStore;

    use super::*;

    #[test]
    fn timeout_schema_states_no_number_the_session_limit_could_contradict() {
        let definition = code_execute_tool_definition().unwrap();
        let timeout = &definition.input_schema["properties"]["timeout_ms"];
        assert!(timeout.is_object());
        assert!(timeout.get("maximum").is_none(), "{timeout}");
    }

    #[test]
    fn output_schema_takes_selected_text_and_media() {
        let validator = jsonschema::validator_for(&code_execution_output_schema()).unwrap();
        let mut report = json!({
            "status":"succeeded", "output_available":true,
            "output":[{"answer":42}], "return_value":null,
            "error":null, "report_ref":"ref:0123456789abcdef/file.json",
            "script_ref":"ref:0123456789abcdef/script.js"
        });
        validator.validate(&report).unwrap();
        report["output"].as_array_mut().unwrap().push(
            json!({"ref":"ref:0123456789abcdef/plot.png","byte_len":4,"media_type":"image/png"}),
        );
        report["media"] = json!(["ref:0123456789abcdef/plot.png"]);
        report["output_errors"] = json!([{
            "selection_index":3, "kind":"media", "request_id":"call-4", "message":"unavailable"
        }]);
        validator.validate(&report).unwrap();
        report["media"] = json!([false]);
        assert!(!validator.is_valid(&report));
    }

    fn arguments(value: Value) -> CodeExecuteArgs {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_stored_script_is_the_same_as_new_code() {
        let blobs = InMemoryBlobStore::new();
        let limits = CodeModeLimits::default();
        let first = arguments(json!({"code": "return args;", "args": {"n": 1}}))
            .admit(&blobs, limits)
            .await
            .unwrap();
        assert_eq!(first.source_ref, BlobRef::from_bytes(b"return args;"));
        assert_eq!(first.args_ref, Some(BlobRef::from_bytes(br#"{"n":1}"#)));
        let short = harness::content_refs::written_ref(&first.source_ref, Some("a.js"), None);
        for reference in [json!(short), json!({"ref": short}), json!(first.source_ref)] {
            let again = arguments(json!({"ref": reference, "args": {"n": 1}}))
                .admit(&blobs, limits)
                .await
                .unwrap();
            assert_eq!(again, first, "{reference}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn args_keep_every_json_value_and_null_is_not_missing() {
        let blobs = InMemoryBlobStore::new();
        for args in [json!(null), json!([]), json!("return 1;"), json!(false)] {
            let admitted = arguments(json!({"code": "return args;", "args": args}))
                .admit(&blobs, CodeModeLimits::default())
                .await
                .unwrap();
            let stored = blobs.read_bytes(&admitted.args_ref.unwrap()).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&stored).unwrap(), args);
        }
        let without = arguments(json!({"code": "return args;"}))
            .admit(&blobs, CodeModeLimits::default())
            .await
            .unwrap();
        assert_eq!(without.args_ref, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn what_cannot_run_is_refused_with_the_field() {
        let blobs = InMemoryBlobStore::new();
        let limits = CodeModeLimits {
            max_source_bytes: 9,
            max_request_bytes: 9,
            ..Default::default()
        };
        let script = blobs.put_bytes(b"return 1;".to_vec()).await.unwrap();
        let long = blobs.put_bytes(b"return 10;".to_vec()).await.unwrap();
        let binary = blobs.put_bytes(vec![0xff, 0xfe]).await.unwrap();
        let blank = blobs.put_bytes(b" \n".to_vec()).await.unwrap();
        let absent = BlobRef::from_bytes(b"absent");
        for (value, part) in [
            (json!({}), "exactly one of code or ref"),
            (
                json!({"code": "return 1;", "ref": script}),
                "exactly one of code or ref",
            ),
            (json!({"code": " "}), "code must be nonempty"),
            (json!({"code": "return 10;"}), "at most 9 bytes"),
            (
                json!({"ref": long}),
                "ref must be nonempty UTF-8 JavaScript of at most 9 bytes",
            ),
            (json!({"ref": binary}), "ref must be nonempty UTF-8"),
            (json!({"ref": blank}), "ref must be nonempty"),
            (
                json!({"ref": "ref:0123456789abcdef"}),
                "ref: nothing is stored",
            ),
            (json!({"ref": "/files/a.js"}), "ref: invalid reference"),
            (json!({"ref": absent}), "ref: "),
            (
                json!({"ref": script, "args": "12345678"}),
                "args has 10 bytes",
            ),
        ] {
            let error = arguments(value.clone())
                .admit(&blobs, limits)
                .await
                .unwrap_err();
            assert!(
                matches!(error, ToolError::InvalidRequest { .. }),
                "{value}: {error}"
            );
            assert!(error.to_string().contains(part), "{value}: {error}");
        }
    }

    #[test]
    fn time_options_cannot_widen_grants() {
        let mut args = arguments(json!({"code": "return 1;", "timeout_ms": 20}));
        let limits = CodeModeLimits {
            timeout_ms: 30,
            ..Default::default()
        };
        assert_eq!(args.effective_limits(limits).unwrap().timeout_ms, 20);
        args.timeout_ms = Some(31);
        assert!(matches!(
            args.effective_limits(limits),
            Err(ToolError::InvalidRequest { .. })
        ));
        args.timeout_ms = Some(0);
        assert!(args.effective_limits(limits).is_err());
        assert!(
            serde_json::from_value::<CodeExecuteArgs>(
                json!({"code":"return 1", "source_ref":"forged"})
            )
            .is_err()
        );
    }
}
