use super::*;
use harness::external::ExternalToolGroup;

/// Executes fold operations against in-memory drafts, as the import activity
/// does against the draft and blob stores.
#[derive(Default)]
struct Store {
    drafts: BTreeMap<String, String>,
    committed: Vec<Committed>,
    output: Option<String>,
}

#[derive(Debug)]
struct Committed {
    item: Item,
    text: Option<String>,
    native: Option<String>,
}

impl Store {
    fn apply(&mut self, ops: Vec<TranscriptOp>) {
        for op in ops {
            match op {
                TranscriptOp::Append {
                    item_id,
                    offset,
                    text,
                    ..
                } => {
                    let draft = self.drafts.entry(item_id).or_default();
                    assert_eq!(draft.len() as u64, offset, "append offset");
                    draft.push_str(&text);
                }
                TranscriptOp::Retire { item_id, size } => {
                    let draft = self.drafts.remove(&item_id).unwrap_or_default();
                    assert_eq!(draft.len() as u64, size, "retired size");
                }
                TranscriptOp::Commit {
                    item,
                    text,
                    native,
                    output,
                } => {
                    let text = self.content(text);
                    let native = self.content(native);
                    if output {
                        self.output = text.clone();
                    }
                    self.committed.push(Committed {
                        item: *item,
                        text,
                        native,
                    });
                }
                TranscriptOp::ClearOutput => self.output = None,
            }
        }
    }

    fn content(&mut self, content: Content) -> Option<String> {
        match content {
            Content::None => None,
            Content::Draft { item_id, size } => {
                let draft = self.drafts.remove(&item_id).expect("sealed draft");
                assert_eq!(draft.len() as u64, size, "sealed size");
                Some(draft)
            }
            Content::Bytes(bytes) => Some(String::from_utf8(bytes).unwrap()),
        }
    }

    fn run(&mut self, fold: &mut TranscriptFold, step: FoldStep) {
        self.apply(step.ops);
        for tool in step.tools {
            let (id, size) = tool.snapshot();
            let snapshot = self.drafts.remove(&id).unwrap_or_default();
            assert_eq!(snapshot.len() as u64, size, "snapshot size");
            let ops = fold.resume_tool(tool, snapshot.as_bytes()).unwrap();
            self.apply(ops);
        }
    }

    fn observe(&mut self, fold: &mut TranscriptFold, seq: u64, frame: Value, received_ms: u64) {
        let line = serde_json::to_vec(&frame).unwrap();
        let step = fold.observe("i", seq, &line, Some(received_ms));
        self.run(fold, step);
    }
}

fn update(body: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":body}})
}

fn chunk(kind: &str, message_id: &str, text: &str) -> Value {
    update(json!({
        "sessionUpdate": kind, "messageId": message_id,
        "content": {"type": "text", "text": text}
    }))
}

#[test]
fn text_chunks_coalesce_per_message_and_kind_and_set_the_run_output() {
    let mut fold = TranscriptFold::default();
    let mut store = Store::default();
    store.observe(&mut fold, 1, chunk("agent_thought_chunk", "t", "think"), 0);
    store.observe(&mut fold, 2, chunk("agent_message_chunk", "a", "Hel"), 0);
    store.observe(&mut fold, 3, chunk("agent_message_chunk", "a", "lo"), 0);
    assert_eq!(store.drafts["i-2-text"], "Hello");
    store.observe(&mut fold, 4, chunk("agent_message_chunk", "b", "Again"), 0);
    store.apply(fold.seal_text());
    assert!(fold.is_empty());
    let items: Vec<_> = store
        .committed
        .iter()
        .map(|c| (c.item.item_id.as_str(), c.item.kind, c.text.as_deref()))
        .collect();
    assert_eq!(
        items,
        [
            ("i-1-text", Kind::Reasoning, Some("think")),
            ("i-2-text", Kind::Assistant, Some("Hello")),
            ("i-4-text", Kind::Assistant, Some("Again")),
        ]
    );
    assert_eq!(store.committed[1].item.native_id.as_deref(), Some("a"));
    assert!(store.committed.iter().all(|c| c.native.is_none()));
    assert_eq!(store.output.as_deref(), Some("Again"));
    assert!(store.drafts.is_empty());
}

#[test]
fn later_activity_clears_the_output_and_permission_requests_seal_text() {
    let mut fold = TranscriptFold::default();
    let mut store = Store::default();
    store.observe(
        &mut fold,
        1,
        chunk("agent_message_chunk", "a", "Let me check."),
        0,
    );
    let permission = json!({"jsonrpc":"2.0","id":5,"method":"session/request_permission",
        "params":{"sessionId":"s","toolCall":{"toolCallId":"c"},"options":[]}});
    store.observe(&mut fold, 2, permission, 0);
    assert_eq!(store.committed.len(), 1);
    assert_eq!(store.output, None);
    store.observe(&mut fold, 3, chunk("agent_message_chunk", "b", "Done."), 0);
    store.observe(
        &mut fold,
        4,
        update(json!({"sessionUpdate":"user_message_chunk",
        "content":{"type":"text","text":"next"}})),
        0,
    );
    assert_eq!(store.committed.len(), 2);
    assert_eq!(store.output, None);
}

#[test]
fn tool_updates_merge_replace_the_preview_and_commit_a_timed_result() {
    let mut fold = TranscriptFold::default();
    let mut store = Store::default();
    store.observe(
        &mut fold,
        1,
        chunk("agent_message_chunk", "a", "Running."),
        0,
    );
    store.observe(
        &mut fold,
        2,
        update(json!({
            "sessionUpdate":"tool_call","toolCallId":"call","title":"cargo test","kind":"execute",
            "status":"pending","rawInput":{"command":"cargo test"}
        })),
        1_000,
    );
    let call = store.committed[1].item.clone();
    assert_eq!(call.kind, Kind::ToolCall);
    assert_eq!(call.item_id, "i-2-call");
    assert_eq!(call.status.as_deref(), Some("pending"));
    assert_eq!(
        store.committed[1].text.as_deref(),
        Some(r#"{"command":"cargo test"}"#)
    );
    let display = call.display.as_ref().unwrap();
    assert_eq!(display.group, ExternalToolGroup::Execute);
    assert_eq!(display.target.as_deref(), Some("cargo test"));
    assert_eq!(store.output, None);
    // Without output the preview shows the title.
    assert_eq!(store.drafts["i-2-result"], "cargo test");
    assert_eq!(
        crate::tool_call_item_id("i-2-result").as_deref(),
        Some("i-2-call")
    );
    assert_eq!(crate::tool_call_item_id("i-1-text"), None);

    let progress = |text: &str| {
        update(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"call","status":"in_progress",
            "content":[{"type":"content","content":{"type":"text","text":text}}]}),
        )
    };
    store.observe(&mut fold, 3, progress("compiling"), 1_200);
    assert_eq!(store.drafts["i-2-result"], "compiling");
    let checkpoint: TranscriptFold =
        serde_json::from_str(&serde_json::to_string(&fold).unwrap()).unwrap();
    assert_eq!(checkpoint, fold);
    let mut fold = checkpoint;
    store.observe(&mut fold, 4, progress("running 3 tests"), 1_300);
    assert_eq!(store.drafts["i-2-result"], "running 3 tests");
    store.observe(
        &mut fold,
        5,
        update(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"call","status":"completed",
            "rawOutput":"ok: 3 passed"}),
        ),
        1_700,
    );
    assert!(fold.is_empty());
    assert!(store.drafts.is_empty());
    let result = &store.committed[2];
    assert_eq!(result.item.kind, Kind::ToolResult);
    assert_eq!(result.item.item_id, "i-2-result");
    // The result names its call item, so readers never parse item ids.
    assert_eq!(
        result.item.call_item_id.as_deref(),
        Some(call.item_id.as_str())
    );
    assert_eq!(call.call_item_id, None);
    assert_eq!(result.item.native_id.as_deref(), Some("call"));
    assert_eq!(result.item.status.as_deref(), Some("completed"));
    assert_eq!(result.item.title.as_deref(), Some("cargo test"));
    assert_eq!(result.item.duration_ms, Some(500));
    assert_eq!(result.text.as_deref(), Some("ok: 3 passed"));
    assert_eq!(result.item.display, call.display);
    let native: Value = serde_json::from_str(result.native.as_deref().unwrap()).unwrap();
    assert_eq!(native["kind"], "execute");
    assert_eq!(native["rawInput"]["command"], "cargo test");
    assert_eq!(native["content"][0]["content"]["text"], "running 3 tests");
}

#[test]
fn sealing_all_items_interrupts_open_tool_calls() {
    let mut fold = TranscriptFold::default();
    let mut store = Store::default();
    store.observe(
        &mut fold,
        1,
        update(
            json!({"sessionUpdate":"tool_call","toolCallId":"slow","title":"Read file",
            "kind":"read","status":"in_progress","locations":[{"path":"/work/a.rs"}]}),
        ),
        10,
    );
    store.observe(
        &mut fold,
        2,
        chunk("agent_message_chunk", "a", "Meanwhile"),
        20,
    );
    let step = fold.seal_all();
    store.run(&mut fold, step);
    assert!(fold.is_empty());
    assert!(store.drafts.is_empty());
    let kinds: Vec<_> = store.committed.iter().map(|c| c.item.kind).collect();
    assert_eq!(kinds, [Kind::ToolCall, Kind::Assistant, Kind::ToolResult]);
    let result = &store.committed[2];
    assert_eq!(result.item.status.as_deref(), Some("interrupted"));
    assert_eq!(result.item.duration_ms, None);
    assert_eq!(result.text, None);
    assert_eq!(
        result.item.display.as_ref().unwrap().target.as_deref(),
        Some("/work/a.rs")
    );
    // The sealed text stays the output; interrupted calls do not replace it.
    assert_eq!(store.output.as_deref(), Some("Meanwhile"));
}

#[test]
fn text_metadata_and_attachments_are_kept_as_native_records() {
    let mut fold = TranscriptFold::default();
    let mut store = Store::default();
    let annotated = |text: &str| {
        update(
            json!({"sessionUpdate":"agent_message_chunk","messageId":"a",
            "content":{"type":"text","text":text,"annotations":{"audience":["user"]}}}),
        )
    };
    store.observe(&mut fold, 1, annotated("one "), 0);
    store.observe(&mut fold, 2, annotated("two"), 0);
    let image = update(
        json!({"sessionUpdate":"agent_message_chunk","messageId":"a",
        "content":{"type":"image","mimeType":"image/png","data":"AA=="}}),
    );
    store.observe(&mut fold, 3, image, 0);
    store.apply(fold.seal_text());
    let [message] = store.committed.as_slice() else {
        panic!("one message")
    };
    assert_eq!(message.text.as_deref(), Some("one two"));
    let records: Value = serde_json::from_str(message.native.as_deref().unwrap()).unwrap();
    assert_eq!(
        records,
        json!([
            {"textOffset":0,"metadata":{"content":{"annotations":{"audience":["user"]}}}},
            {"textOffset":7,"metadata":{"content":{"type":"image","mimeType":"image/png","data":"AA=="}}}
        ])
    );
}

#[test]
fn long_native_ids_are_digested_and_other_frames_are_ignored() {
    let mut fold = TranscriptFold::default();
    let mut store = Store::default();
    let long = "x".repeat(MAX_NATIVE_ID_BYTES + 1);
    store.observe(&mut fold, 1, chunk("agent_message_chunk", &long, "hi"), 0);
    for (seq, frame) in [
        (
            2,
            json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}),
        ),
        (3, update(json!({"sessionUpdate":"plan","entries":[]}))),
        (
            4,
            update(json!({"sessionUpdate":"tool_call","title":"no id"})),
        ),
    ] {
        store.observe(&mut fold, seq, frame, 0);
    }
    assert!(fold.observe("i", 5, b"not json", None).ops.is_empty());
    store.apply(fold.seal_text());
    assert_eq!(store.committed.len(), 1);
    assert_eq!(
        store.committed[0].item.native_id,
        Some(BlobRef::from_bytes(long.as_bytes()).to_string())
    );
}

#[test]
fn a_corrupt_snapshot_is_reported() {
    let mut fold = TranscriptFold::default();
    let line = serde_json::to_vec(&update(
        json!({"sessionUpdate":"tool_call","toolCallId":"c","status":"pending"}),
    ))
    .unwrap();
    let step = fold.observe("i", 1, &line, None);
    let [tool] = <[ToolStep; 1]>::try_from(step.tools).unwrap();
    assert!(matches!(
        fold.resume_tool(tool, b"[1]"),
        Err(AcpError::ToolSnapshot(_))
    ));
}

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
