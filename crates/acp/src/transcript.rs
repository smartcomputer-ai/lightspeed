//! Fold journaled `session/update` frames into coalesced transcript items.
//!
//! The fold holds item identities and draft byte counts, never content. It
//! returns [`TranscriptOp`]s for the caller to execute in order against its
//! draft and blob stores. A tool update also needs the call's accumulated
//! snapshot, which lives in a private draft: the caller reads that draft for
//! each [`ToolStep`] and hands it back through [`TranscriptFold::resume_tool`].

use super::*;
use harness::{
    BlobRef,
    external::{ExternalItemKind as Kind, ExternalTranscriptItem as Item},
    storage::DraftItemKind,
};
use serde_json::Map;
use std::collections::BTreeMap;

/// Longest native identifier kept verbatim; a longer one becomes its digest.
const MAX_NATIVE_ID_BYTES: usize = 512;
/// Characters kept from an agent-supplied title or status.
const MAX_LABEL_CHARS: usize = 512;

/// A tool call's transcript item and its result item share a prefix. The
/// result's live draft carries the result item's id.
const TOOL_CALL_SUFFIX: &str = "-call";
const TOOL_RESULT_SUFFIX: &str = "-result";

/// The tool call item whose output a tool draft or tool result item shows.
pub fn tool_call_item_id(result_item_id: &str) -> Option<String> {
    result_item_id
        .strip_suffix(TOOL_RESULT_SUFFIX)
        .map(|prefix| format!("{prefix}{TOOL_CALL_SUFFIX}"))
}

/// Open items of one instance's run, checkpointed between journal pages.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptFold {
    text: Option<OpenText>,
    tools: BTreeMap<String, OpenTool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OpenText {
    id: String,
    kind: Kind,
    native_id: Option<String>,
    size: u64,
    metadata_size: u64,
    metadata_digest: Option<BlobRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OpenTool {
    started_ms: Option<u64>,
    result_id: String,
    snapshot_size: u64,
    display_size: u64,
}

/// One storage step. Execute operations in the order returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptOp {
    /// Append to a draft item whose size before this append is `offset`.
    /// `DraftItemKind::Native` drafts are private fold state.
    Append {
        item_id: String,
        kind: DraftItemKind,
        offset: u64,
        text: String,
    },
    /// Discard a draft item's `size` bytes. A later append restarts it at
    /// offset zero.
    Retire { item_id: String, size: u64 },
    /// Publish `text` and `native` as blobs, set them as the item's
    /// `text_ref` and `native_ref`, and commit the item. When `output` is
    /// set, the item's text becomes the run's output.
    Commit {
        item: Box<Item>,
        text: Content,
        native: Content,
        output: bool,
    },
    /// Activity followed the last assistant message; the run has no output
    /// until another assistant message is committed.
    ClearOutput,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    None,
    /// The draft item's `size` bytes; publishing retires the draft.
    Draft {
        item_id: String,
        size: u64,
    },
    Bytes(Vec<u8>),
}

/// Operations for one observation, then tool updates that wait for their
/// snapshots. Resolve each tool step in order after executing `ops`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FoldStep {
    pub ops: Vec<TranscriptOp>,
    pub tools: Vec<ToolStep>,
}

/// A tool call update or seal waiting for the call's accumulated snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolStep {
    call_id: String,
    tool: OpenTool,
    /// `None` seals a call the agent never completed.
    update: Option<Value>,
    received_ms: Option<u64>,
}

impl ToolStep {
    /// The private draft holding the snapshot, and its size. The caller reads
    /// and retires it before resuming; the fold rewrites it if the call stays open.
    pub fn snapshot(&self) -> (String, u64) {
        (self.tool.snapshot_id(), self.tool.snapshot_size)
    }
}

impl OpenTool {
    fn snapshot_id(&self) -> String {
        format!("{}-native", self.result_id)
    }
}

impl TranscriptFold {
    /// Whether any item is open.
    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.tools.is_empty()
    }

    /// Interpret one journaled frame received at `received_ms`. Item IDs are
    /// `item_prefix` and the journal sequence. Frames that are not
    /// conversation content yield nothing.
    pub fn observe(
        &mut self,
        item_prefix: &str,
        seq: u64,
        line: &[u8],
        received_ms: Option<u64>,
    ) -> FoldStep {
        let mut step = FoldStep::default();
        let Ok(frame) = serde_json::from_slice::<Value>(line) else {
            return step;
        };
        if frame["method"] == "session/request_permission" && frame.get("id").is_some() {
            step.ops = self.seal_text();
            step.ops.push(TranscriptOp::ClearOutput);
            return step;
        }
        if frame["method"] != "session/update" || frame.get("id").is_some() {
            return step;
        }
        let update = &frame["params"]["update"];
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                self.add_text(&mut step.ops, item_prefix, seq, Kind::Assistant, update);
            }
            Some("agent_thought_chunk") => {
                self.add_text(&mut step.ops, item_prefix, seq, Kind::Reasoning, update);
            }
            Some("tool_call" | "tool_call_update") => {
                step.ops = self.seal_text();
                step.ops.push(TranscriptOp::ClearOutput);
                self.tool(&mut step, item_prefix, seq, update, received_ms);
            }
            Some("user_message_chunk") => {
                step.ops = self.seal_text();
                step.ops.push(TranscriptOp::ClearOutput);
            }
            _ => {}
        }
        step
    }

    /// Commit the open assistant or reasoning message, if any.
    pub fn seal_text(&mut self) -> Vec<TranscriptOp> {
        let Some(mut open) = self.text.take() else {
            return Vec::new();
        };
        let mut ops = Vec::new();
        let metadata_id = format!("{}-native", open.id);
        if open.metadata_size != 0 {
            append(
                &mut ops,
                &metadata_id,
                DraftItemKind::Native,
                &mut open.metadata_size,
                "]",
            );
        }
        let assistant = open.kind == Kind::Assistant;
        if !assistant {
            ops.push(TranscriptOp::ClearOutput);
        }
        ops.push(TranscriptOp::Commit {
            text: draft(&open.id, open.size),
            native: draft(&metadata_id, open.metadata_size),
            item: Box::new(Item {
                item_id: open.id,
                kind: open.kind,
                duration_ms: None,
                text_ref: None,
                native_ref: None,
                call_item_id: None,
                native_id: open.native_id,
                title: None,
                status: None,
                display: None,
            }),
            output: assistant,
        });
        ops
    }

    /// Commit every open item: the text message, then each tool call as an
    /// interrupted result once its snapshot is supplied.
    pub fn seal_all(&mut self) -> FoldStep {
        FoldStep {
            ops: self.seal_text(),
            tools: std::mem::take(&mut self.tools)
                .into_iter()
                .map(|(call_id, tool)| ToolStep {
                    call_id,
                    tool,
                    update: None,
                    received_ms: None,
                })
                .collect(),
        }
    }

    /// Continue a tool step with the bytes of its snapshot draft.
    pub fn resume_tool(
        &mut self,
        step: ToolStep,
        snapshot: &[u8],
    ) -> Result<Vec<TranscriptOp>, AcpError> {
        let ToolStep {
            call_id,
            mut tool,
            update,
            received_ms,
        } = step;
        let mut ops = Vec::new();
        let Some(update) = update else {
            let merged = parse_snapshot(snapshot)?;
            finish_tool(&mut ops, call_id, tool, &Value::Object(merged), true, None);
            return Ok(ops);
        };
        if update["status"] == "in_progress" && tool.started_ms.is_none() {
            tool.started_ms = received_ms;
        }
        let mut merged = if snapshot.is_empty() {
            Map::new()
        } else {
            parse_snapshot(snapshot)?
        };
        if let Some(fields) = update.as_object() {
            merged.extend(fields.clone());
        }
        let merged = Value::Object(merged);
        if matches!(update["status"].as_str(), Some("completed" | "failed")) {
            let duration_ms = tool_duration_ms(&update, tool.started_ms, received_ms);
            finish_tool(&mut ops, call_id, tool, &merged, false, duration_ms);
            return Ok(ops);
        }
        tool.snapshot_size = 0;
        let record = merged.to_string();
        append(
            &mut ops,
            &tool.snapshot_id(),
            DraftItemKind::Native,
            &mut tool.snapshot_size,
            &record,
        );
        // ACP tool progress can replace previous content. The draft identity
        // stays fixed while the visible replacement and native state change together.
        let display = tool_output(&merged);
        let display = if display.is_empty() {
            label(&merged, "title").unwrap_or_default()
        } else {
            display
        };
        replace_display(&mut ops, &mut tool, &display);
        self.tools.insert(call_id, tool);
        Ok(ops)
    }

    fn add_text(
        &mut self,
        ops: &mut Vec<TranscriptOp>,
        item_prefix: &str,
        seq: u64,
        kind: Kind,
        update: &Value,
    ) {
        let mut meta = update.clone();
        let Some(object) = meta.as_object_mut() else {
            return;
        };
        object.remove("sessionUpdate");
        let native_id = object
            .remove("messageId")
            .and_then(|v| v.as_str().map(identity));
        let mut text = String::new();
        if let Some(content) = object.get_mut("content").and_then(Value::as_object_mut)
            && content.get("type").and_then(Value::as_str) == Some("text")
        {
            if let Some(Value::String(chunk)) = content.remove("text") {
                text = chunk
            }
            content.remove("type");
            if content.is_empty() {
                object.remove("content");
            }
        }
        let has_metadata = !object.is_empty();
        if text.is_empty() && !has_metadata {
            return;
        }
        if self
            .text
            .as_ref()
            .is_some_and(|old| old.kind != kind || old.native_id != native_id)
        {
            ops.extend(self.seal_text());
        }
        let mut open = self.text.take().unwrap_or_else(|| OpenText {
            id: format!("{item_prefix}-{seq}-text"),
            kind,
            native_id,
            size: 0,
            metadata_size: 0,
            metadata_digest: None,
        });
        let attachment = meta.get("content").and_then(|v| v.get("type")).is_some();
        let metadata_digest =
            has_metadata.then(|| BlobRef::from_bytes(meta.to_string().as_bytes()));
        if attachment || open.metadata_digest != metadata_digest {
            open.metadata_digest = metadata_digest;
            let separator = if open.metadata_size == 0 { "[" } else { "," };
            let record = json!({"textOffset":open.size,"metadata":meta});
            append(
                ops,
                &format!("{}-native", open.id),
                DraftItemKind::Native,
                &mut open.metadata_size,
                &format!("{separator}{record}"),
            );
        }
        append(
            ops,
            &open.id,
            if kind == Kind::Assistant {
                DraftItemKind::Assistant
            } else {
                DraftItemKind::Reasoning
            },
            &mut open.size,
            &text,
        );
        ops.push(TranscriptOp::ClearOutput);
        self.text = Some(open);
    }

    fn tool(
        &mut self,
        step: &mut FoldStep,
        item_prefix: &str,
        seq: u64,
        update: &Value,
        received_ms: Option<u64>,
    ) {
        let Some(call_id) = update["toolCallId"].as_str().map(identity) else {
            return;
        };
        let tool = if let Some(existing) = self.tools.remove(&call_id) {
            existing
        } else {
            step.ops.push(TranscriptOp::Commit {
                item: Box::new(Item {
                    kind: Kind::ToolCall,
                    duration_ms: None,
                    item_id: format!("{item_prefix}-{seq}{TOOL_CALL_SUFFIX}"),
                    call_item_id: None,
                    native_id: Some(call_id.clone()),
                    title: label(update, "title"),
                    status: label(update, "status"),
                    text_ref: None,
                    native_ref: None,
                    display: tool_display(update),
                }),
                text: update.get("rawInput").map_or(Content::None, |input| {
                    Content::Bytes(input.to_string().into_bytes())
                }),
                native: Content::Bytes(update.to_string().into_bytes()),
                output: false,
            });
            OpenTool {
                started_ms: None,
                result_id: format!("{item_prefix}-{seq}{TOOL_RESULT_SUFFIX}"),
                snapshot_size: 0,
                display_size: 0,
            }
        };
        step.tools.push(ToolStep {
            call_id,
            tool,
            update: Some(update.clone()),
            received_ms,
        });
    }
}

fn append(ops: &mut Vec<TranscriptOp>, id: &str, kind: DraftItemKind, size: &mut u64, text: &str) {
    if text.is_empty() {
        return;
    }
    ops.push(TranscriptOp::Append {
        item_id: id.to_owned(),
        kind,
        offset: *size,
        text: text.to_owned(),
    });
    *size += text.len() as u64;
}

fn draft(id: &str, size: u64) -> Content {
    if size == 0 {
        Content::None
    } else {
        Content::Draft {
            item_id: id.to_owned(),
            size,
        }
    }
}

fn replace_display(ops: &mut Vec<TranscriptOp>, tool: &mut OpenTool, text: &str) {
    ops.push(TranscriptOp::Retire {
        item_id: tool.result_id.clone(),
        size: tool.display_size,
    });
    tool.display_size = 0;
    append(
        ops,
        &tool.result_id,
        DraftItemKind::Tool,
        &mut tool.display_size,
        text,
    );
}

fn finish_tool(
    ops: &mut Vec<TranscriptOp>,
    call_id: String,
    mut tool: OpenTool,
    merged: &Value,
    incomplete: bool,
    duration_ms: Option<u64>,
) {
    replace_display(ops, &mut tool, "");
    let text = tool_output(merged);
    let call_item_id = tool_call_item_id(&tool.result_id);
    ops.push(TranscriptOp::Commit {
        item: Box::new(Item {
            kind: Kind::ToolResult,
            duration_ms,
            item_id: tool.result_id,
            call_item_id,
            native_id: Some(call_id),
            title: label(merged, "title"),
            status: if incomplete {
                Some("interrupted".into())
            } else {
                label(merged, "status")
            },
            text_ref: None,
            native_ref: None,
            display: tool_display(merged),
        }),
        text: if text.is_empty() {
            Content::None
        } else {
            Content::Bytes(text.into_bytes())
        },
        native: Content::Bytes(merged.to_string().into_bytes()),
        output: false,
    });
}

fn parse_snapshot(bytes: &[u8]) -> Result<Map<String, Value>, AcpError> {
    serde_json::from_slice(bytes).map_err(|error| AcpError::ToolSnapshot(error.to_string()))
}

/// An adapter may supply explicit timing on the terminal update. Co-observed
/// stdout frames cannot establish an elapsed interval at millisecond resolution.
fn tool_duration_ms(update: &Value, start: Option<u64>, end: Option<u64>) -> Option<u64> {
    update["durationMs"]
        .as_u64()
        .or_else(|| update["_meta"]["durationMs"].as_u64())
        .or_else(|| end?.checked_sub(start?).filter(|ms| *ms > 0))
}

fn identity(id: &str) -> String {
    if id.len() <= MAX_NATIVE_ID_BYTES {
        return id.into();
    }
    BlobRef::from_bytes(id.as_bytes()).to_string()
}

fn label(value: &Value, key: &str) -> Option<String> {
    value[key]
        .as_str()
        .map(|s| s.chars().take(MAX_LABEL_CHARS).collect())
}

fn tool_output(value: &Value) -> String {
    if let Some(output) = value.get("rawOutput").filter(|v| !v.is_null()) {
        return output
            .as_str()
            .map_or_else(|| output.to_string(), str::to_owned);
    }
    value["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["content"]["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests;
