//! Commit the exact native journal interval chosen by the cancellable long read.
//! The transaction saves open items and their source cursor with any completed
//! semantic events. A lost activity response can be replayed from its receipt.
mod blocks;
mod legacy;

use super::{ActivityState, activity_error, client, invalid, journal_error, session_store_failure};
use environment_protocol::{
    data::agent::{AgentJournalEntry, ReadAgentParams},
    ids::AgentInstanceId,
};
use harness::{
    BlobRef,
    external::{ExternalEvent, ExternalItemKind as Kind, ExternalTranscriptItem as Item},
    storage::{
        BlobStore, DraftBlock, DraftItemKind, DraftMutation, ExternalDraftPage, SessionDraftStore,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use temporal_workflow::{ExternalCommitRequest as Request, ExternalCommitResult};
use temporalio_sdk::activities::ActivityError;

#[derive(Default, Serialize, Deserialize)]
struct Checkpoint {
    run_id: Option<u64>,
    #[serde(default)]
    legacy: bool,
    text: Option<TextItem>,
    tools: BTreeMap<String, Tool>,
    output: Option<BlobRef>,
}
#[derive(Serialize, Deserialize)]
struct TextItem {
    id: String,
    kind: Kind,
    native_id: Option<String>,
    size: u64,
    metadata_size: u64,
    #[serde(default)]
    metadata_digest: Option<BlobRef>,
}
#[derive(Serialize, Deserialize)]
struct Tool {
    #[serde(default)]
    started_ms: Option<u64>,
    result_id: String,
    native_size: u64,
    display_size: u64,
}
struct Page<'a> {
    request: &'a Request,
    drafts: &'a dyn SessionDraftStore,
    blobs: &'a dyn BlobStore,
    state: Checkpoint,
    blocks: BTreeMap<String, DraftBlock>,
    mutations: Vec<DraftMutation>,
    events: Vec<ExternalEvent>,
}

pub(in crate::worker::activities) async fn commit(
    state: &ActivityState,
    request: Request,
) -> Result<ExternalCommitResult, ActivityError> {
    let storage = state.storage();
    let drafts = storage
        .drafts
        .as_deref()
        .ok_or_else(|| invalid("external transcript store unavailable"))?;
    let stored = drafts
        .external_draft_checkpoint(&request.session_id, &request.instance_id)
        .await
        .map_err(session_store_failure)?;
    let checkpoint: Checkpoint = if stored.state.is_null() {
        Checkpoint::default()
    } else {
        serde_json::from_value(stored.state).map_err(invalid)?
    };
    let first_checkpoint = stored.receipt.is_none();
    if let Some(previous) = stored.receipt {
        if checkpoint.run_id == request.run_id
            && previous.from == request.from
            && previous.through == request.through
            && previous.finalized == request.finalized
        {
            return Ok(ExternalCommitResult {
                head: previous.head,
                output: checkpoint.output,
            });
        }
        if stored.cursor != request.from {
            return Err(invalid("external semantic cursor conflict"));
        }
    }
    let mut page = Page {
        request: &request,
        drafts,
        blobs: storage.blobs.as_ref(),
        state: checkpoint,
        blocks: BTreeMap::new(),
        mutations: vec![],
        events: vec![],
    };
    if page.state.run_id != request.run_id {
        if page.state.text.is_some() || !page.state.tools.is_empty() {
            return Err(invalid(
                "external run changed while transcript items were open",
            ));
        }
        page.state = Checkpoint {
            run_id: request.run_id,
            ..Default::default()
        };
    }
    if first_checkpoint
        && request.from > 0
        && let (Some(run_id), Some(head)) = (request.run_id, &request.expected_head)
    {
        page.state.legacy = legacy::has_legacy_prefix(
            storage.sessions.as_ref(),
            &request.session_id,
            run_id,
            &request.instance_id,
            head.seq,
        )
        .await?;
    }
    if request.from < request.through && !request.replay && request.run_id.is_some() {
        let client = client(state, &request.environment_id).await?;
        let limits = client
            .initialize_response()
            .limits
            .agent
            .as_ref()
            .ok_or_else(|| invalid("agent journal unavailable"))?;
        let mut cursor = request.from;
        let instance_id = AgentInstanceId::new(&request.instance_id).map_err(invalid)?;
        let mut legacy = legacy::Batch::default();
        while cursor < request.through {
            let response = client
                .read_agent(&ReadAgentParams {
                    instance_id: instance_id.clone(),
                    after: cursor,
                    ack: None,
                    max_entries: limits.max_read_entries.min(64),
                    wait_ms: 0,
                    stderr_tail_bytes: 0,
                })
                .await
                .map_err(journal_error)?;
            if response.next == cursor {
                return Err(invalid("selected external journal interval is missing"));
            }
            for entry in response.entries {
                match entry {
                    AgentJournalEntry::Gap { from, through, .. } if from <= request.through => {
                        page.finish_items().await?;
                        cursor = through.min(request.through);
                    }
                    AgentJournalEntry::Message {
                        seq,
                        data,
                        received_ms,
                    } if seq <= request.through => {
                        if page.state.legacy {
                            legacy.push(seq, data.as_bytes());
                        } else if request.visible_through.is_none_or(|last| seq <= last) {
                            page.observe(seq, data.as_bytes(), received_ms).await?;
                        }
                        cursor = seq;
                    }
                    _ => break,
                }
            }
        }
        // An assistant message may straddle deployment: its first bytes are
        // already acknowledged in a legacy batch. Preserve the old grouping
        // through this run, then switch on the next run's first page.
        if let Some(event) = legacy
            .finish(page.blobs, request.run_id, &request.instance_id)
            .await?
        {
            page.events.push(event);
        }
    }
    if request.finalized {
        page.finish_items().await?;
    } else if request.steering_accepted {
        // Some adapters never echo the user message. A confirmed injection
        // separates assistant messages while outstanding tool calls continue.
        page.finish_text().await?;
    }
    let events = page
        .events
        .iter()
        .map(|e| e.uncommitted(request.observed_at_ms))
        .collect::<Result<_, _>>()
        .map_err(invalid)?;
    page.mutations
        .extend(page.blocks.into_values().map(DraftMutation::Append));
    let checkpoint = serde_json::to_value(&page.state).map_err(invalid)?;
    let head = drafts
        .apply_external_draft_page(
            &request.session_id,
            ExternalDraftPage {
                run_id: request.run_id,
                instance_id: request.instance_id.clone(),
                expected_cursor: request.from,
                through: request.through,
                finalized: request.finalized,
                expected_head: request.expected_head.clone(),
                mutations: page.mutations,
                checkpoint,
                events,
            },
        )
        .await
        .map_err(session_store_failure)?;
    Ok(ExternalCommitResult {
        head,
        output: page.state.output,
    })
}

impl Page<'_> {
    async fn blob(&self, data: Vec<u8>) -> Result<BlobRef, ActivityError> {
        self.blobs.put_bytes(data).await.map_err(activity_error)
    }
    fn emit(&mut self, item: Item) {
        if let Some(run_id) = self.request.run_id {
            self.events.push(ExternalEvent::TranscriptItemCommitted {
                run_id,
                instance_id: self.request.instance_id.clone(),
                item,
            });
        }
    }
    async fn finish_text(&mut self) -> Result<(), ActivityError> {
        let Some(mut open) = self.state.text.take() else {
            return Ok(());
        };
        let text_ref = self.seal_text_blob(&open.id, open.size).await?;
        let metadata_id = format!("{}-native", open.id);
        if open.metadata_size != 0 {
            self.put_block(
                &metadata_id,
                DraftItemKind::Native,
                &mut open.metadata_size,
                "]",
            );
        }
        let native_ref = self
            .seal_text_blob(&metadata_id, open.metadata_size)
            .await?;
        self.state.output = if open.kind == Kind::Assistant {
            text_ref.clone()
        } else {
            None
        };
        self.emit(Item {
            item_id: open.id,
            kind: open.kind,
            duration_ms: None,
            text_ref,
            native_ref,
            native_id: open.native_id,
            title: None,
            status: None,
        });
        Ok(())
    }
    async fn observe(
        &mut self,
        seq: u64,
        line: &[u8],
        received_ms: Option<u64>,
    ) -> Result<(), ActivityError> {
        let Ok(frame) = serde_json::from_slice::<Value>(line) else {
            return Ok(());
        };
        if frame["method"] == "session/request_permission" && frame.get("id").is_some() {
            self.finish_text().await?;
            self.state.output = None;
            return Ok(());
        }
        if frame["method"] != "session/update" || frame.get("id").is_some() {
            return Ok(());
        }
        let update = &frame["params"]["update"];
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => self.add_text(seq, Kind::Assistant, update).await?,
            Some("agent_thought_chunk") => self.add_text(seq, Kind::Reasoning, update).await?,
            Some("tool_call" | "tool_call_update") => {
                self.finish_text().await?;
                self.state.output = None;
                self.tool(seq, update, received_ms).await?;
            }
            Some("user_message_chunk") => {
                self.finish_text().await?;
                self.state.output = None;
            }
            _ => {}
        }
        Ok(())
    }
    async fn add_text(
        &mut self,
        seq: u64,
        kind: Kind,
        update: &Value,
    ) -> Result<(), ActivityError> {
        let mut meta = update.clone();
        let object = meta.as_object_mut().expect("recognized ACP update");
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
        if text.is_empty() && object.is_empty() {
            return Ok(());
        }
        if self
            .state
            .text
            .as_ref()
            .is_some_and(|old| old.kind != kind || old.native_id != native_id)
        {
            self.finish_text().await?;
        }
        let mut open = self.state.text.take().unwrap_or_else(|| TextItem {
            id: format!("{}-{seq}-text", self.request.instance_id),
            kind,
            native_id,
            size: 0,
            metadata_size: 0,
            metadata_digest: None,
        });
        let attachment = meta.get("content").and_then(|v| v.get("type")).is_some();
        let has_metadata = !meta.as_object().unwrap().is_empty();
        let metadata_digest = has_metadata
            .then(|| serde_json::to_vec(&meta).map(|bytes| BlobRef::from_bytes(&bytes)))
            .transpose()
            .map_err(invalid)?;
        if attachment || open.metadata_digest != metadata_digest {
            open.metadata_digest = metadata_digest;
            let prefix = if open.metadata_size == 0 { "[" } else { "," };
            let record = serde_json::to_string(&json!({"textOffset":open.size,"metadata":meta}))
                .map_err(invalid)?;
            self.put_block(
                &format!("{}-native", open.id),
                DraftItemKind::Native,
                &mut open.metadata_size,
                &format!("{prefix}{record}"),
            );
        }
        self.put_block(
            &open.id,
            if kind == Kind::Assistant {
                DraftItemKind::Assistant
            } else {
                DraftItemKind::Reasoning
            },
            &mut open.size,
            &text,
        );
        self.state.output = None;
        self.state.text = Some(open);
        Ok(())
    }
    async fn tool(
        &mut self,
        seq: u64,
        update: &Value,
        received_ms: Option<u64>,
    ) -> Result<(), ActivityError> {
        let Some(call_id) = update["toolCallId"].as_str().map(identity) else {
            return Ok(());
        };
        let mut tool = if let Some(existing) = self.state.tools.remove(&call_id) {
            existing
        } else {
            let native = self
                .blob(serde_json::to_vec(update).map_err(invalid)?)
                .await?;
            let args = match update.get("rawInput") {
                Some(input) => Some(
                    self.blob(serde_json::to_vec(input).map_err(invalid)?)
                        .await?,
                ),
                None => None,
            };
            self.emit(Item {
                kind: Kind::ToolCall,
                duration_ms: None,
                item_id: format!("{}-{seq}-call", self.request.instance_id),
                native_id: Some(call_id.clone()),
                title: label(update, "title"),
                status: label(update, "status"),
                text_ref: args,
                native_ref: Some(native),
            });
            Tool {
                started_ms: None,
                result_id: format!("{}-{seq}-result", self.request.instance_id),
                native_size: 0,
                display_size: 0,
            }
        };
        if update["status"] == "in_progress" && tool.started_ms.is_none() {
            tool.started_ms = received_ms;
        }
        let native_key = format!("{}-native", tool.result_id);
        let previous = self.take_bytes(&native_key, tool.native_size).await?;
        let mut merged = if previous.is_empty() {
            serde_json::Map::new()
        } else {
            serde_json::from_slice(&previous).map_err(invalid)?
        };
        if let Some(fields) = update.as_object() {
            merged.extend(fields.clone());
        }
        let merged = Value::Object(merged);
        let record = serde_json::to_string(&merged).map_err(invalid)?;
        tool.native_size = 0;
        self.put_block(
            &native_key,
            DraftItemKind::Native,
            &mut tool.native_size,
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
        self.replace_tool_display(&mut tool, &display);
        if matches!(update["status"].as_str(), Some("completed" | "failed")) {
            let duration_ms = tool_duration_ms(update, tool.started_ms, received_ms);
            self.finish_tool(call_id, tool, false, duration_ms).await?;
        } else {
            self.state.tools.insert(call_id, tool);
        }
        Ok(())
    }
    fn replace_tool_display(&mut self, tool: &mut Tool, text: &str) {
        let stored = self
            .blocks
            .remove(&tool.result_id)
            .map_or(tool.display_size, |block| block.offset);
        if stored != 0 {
            self.mutations.push(DraftMutation::Retire {
                item_id: tool.result_id.clone(),
            });
        }
        tool.display_size = 0;
        self.put_block(
            &tool.result_id,
            DraftItemKind::Tool,
            &mut tool.display_size,
            text,
        );
    }
    async fn finish_tool(
        &mut self,
        call_id: String,
        mut tool: Tool,
        incomplete: bool,
        duration_ms: Option<u64>,
    ) -> Result<(), ActivityError> {
        let bytes = self
            .take_bytes(&format!("{}-native", tool.result_id), tool.native_size)
            .await?;
        let merged: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
        self.replace_tool_display(&mut tool, "");
        let text = tool_output(&merged);
        let text_ref = if text.is_empty() {
            None
        } else {
            Some(self.blob(text.into_bytes()).await?)
        };
        let native_ref = Some(
            self.blob(serde_json::to_vec(&merged).map_err(invalid)?)
                .await?,
        );
        self.emit(Item {
            kind: Kind::ToolResult,
            duration_ms,
            item_id: tool.result_id,
            native_id: Some(call_id),
            title: label(&merged, "title"),
            status: if incomplete {
                Some("interrupted".into())
            } else {
                label(&merged, "status")
            },
            text_ref,
            native_ref,
        });
        Ok(())
    }
    async fn finish_items(&mut self) -> Result<(), ActivityError> {
        self.finish_text().await?;
        for (id, tool) in std::mem::take(&mut self.state.tools) {
            self.finish_tool(id, tool, true, None).await?;
        }
        Ok(())
    }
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
    if id.len() <= 512 {
        return id.into();
    }
    BlobRef::from_bytes(id.as_bytes()).to_string()
}

fn label(value: &Value, key: &str) -> Option<String> {
    value[key].as_str().map(|s| s.chars().take(512).collect())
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
mod tests {
    use super::*;

    #[test]
    fn result_timing_uses_agent_measurements_then_per_instance_observations() {
        assert_eq!(
            tool_duration_ms(&json!({"durationMs":0}), Some(8), Some(13)),
            Some(0)
        );
        assert_eq!(
            tool_duration_ms(&json!({"_meta":{"durationMs":35}}), None, None),
            Some(35)
        );
        assert_eq!(tool_duration_ms(&json!({}), Some(8), Some(13)), Some(5));
        for (start, end) in [
            (None, Some(13)),
            (Some(8), None),
            (Some(8), Some(8)),
            (Some(13), Some(8)),
        ] {
            assert_eq!(tool_duration_ms(&json!({}), start, end), None);
        }
    }
}
