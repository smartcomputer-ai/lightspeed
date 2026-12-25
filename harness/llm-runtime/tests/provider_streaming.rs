//! Streamed generations through a real client and a local listener. Each
//! provider's stream must commit exactly what the same response returned as one
//! JSON body commits, while its visible text reaches the draft preview before
//! the stream ends.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use harness::{
    BlobRef, ContentRef, ContextEntry, ContextEntryId, ContextEntryKind, ContextEntrySource,
    ContextMessageRole, ContextSnapshot, CoreAgentLlm as _, LlmGenerationRequest,
    LlmGenerationResult, LlmGenerationStatus, LlmRequest, ModelSelection, ProviderApiKind, RunId,
    SessionId, SessionPosition, TurnId,
    storage::{
        DraftBlock, DraftItemKind, DraftSnapshot, DraftSource, ExternalImportCommit,
        ExternalImportState, InMemoryBlobStore, SessionDraftStore, SessionStoreError,
    },
};
use llm_clients::{
    anthropic::messages as am,
    openai::{completions as oai_c, responses as oai},
};
use llm_runtime::{
    AnthropicMessagesLlmAdapter, LlmAdapterRegistry, LlmGenerationAdapter, LlmRuntime,
    OpenAiCompletionsLlmAdapter, OpenAiResponsesLlmAdapter,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

/// Longer than the preview's flush interval, so text sent before the pause is
/// published while the stream is still open.
const PAUSE: Duration = Duration::from_millis(800);

/// One scripted reply: a complete JSON body, or an event stream whose parts
/// are separated by a pause.
enum Reply {
    Json(Value),
    Stream(Vec<String>),
}

async fn read_request(stream: &mut TcpStream) -> Value {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = stream.read(&mut buffer).await.expect("read");
        assert!(read > 0, "client hung up before finishing its request");
        bytes.extend_from_slice(&buffer[..read]);
        let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
        let size: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .map_or(0, |value| value.parse().expect("content length"));
        if bytes.len() >= end + 4 + size {
            return serde_json::from_slice(&bytes[end + 4..end + 4 + size]).expect("JSON request");
        }
    }
}

/// Answers one connection per reply, in order, and hands back each request
/// body once the reply is written.
async fn scripted_server(replies: Vec<Reply>) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for reply in replies {
            let (mut stream, _) = listener.accept().await.expect("accept");
            requests.push(read_request(&mut stream).await);
            match reply {
                Reply::Json(body) => {
                    let body = body.to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.expect("write");
                }
                Reply::Stream(parts) => {
                    // The body ends when the connection closes.
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                              cache-control: no-cache\r\nconnection: close\r\n\r\n",
                        )
                        .await
                        .expect("write head");
                    for (index, part) in parts.iter().enumerate() {
                        if index > 0 {
                            tokio::time::sleep(PAUSE).await;
                        }
                        stream.write_all(part.as_bytes()).await.expect("write part");
                        stream.flush().await.expect("flush");
                    }
                }
            }
            stream.shutdown().await.expect("close");
        }
        requests
    });
    (format!("http://{address}/v1"), server)
}

/// Server-sent events named by their `type`, as Anthropic and Responses send.
fn typed_events(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

/// Unnamed data events, as Chat Completions sends.
fn data_events(chunks: &[Value]) -> String {
    chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DraftWrite {
    Begin(DraftSource),
    Append(DraftSource, DraftBlock),
}

/// Records native preview writes. A native generation never touches the
/// external import half of the store.
#[derive(Default)]
struct RecordingDrafts {
    writes: Mutex<Vec<DraftWrite>>,
}

impl RecordingDrafts {
    fn writes(&self) -> Vec<DraftWrite> {
        self.writes.lock().unwrap().clone()
    }
}

fn unused() -> SessionStoreError {
    SessionStoreError::Store {
        message: "a native generation used the external import store".into(),
    }
}

#[async_trait]
impl SessionDraftStore for RecordingDrafts {
    async fn begin_draft_attempt(
        &self,
        session: &SessionId,
        source: &DraftSource,
    ) -> Result<(), SessionStoreError> {
        assert_eq!(session.as_str(), "provider-streaming");
        self.writes
            .lock()
            .unwrap()
            .push(DraftWrite::Begin(source.clone()));
        Ok(())
    }

    async fn append_draft(
        &self,
        session: &SessionId,
        source: &DraftSource,
        block: DraftBlock,
    ) -> Result<(), SessionStoreError> {
        assert_eq!(session.as_str(), "provider-streaming");
        self.writes
            .lock()
            .unwrap()
            .push(DraftWrite::Append(source.clone(), block));
        Ok(())
    }

    async fn draft_snapshot(&self, _: &SessionId) -> Result<DraftSnapshot, SessionStoreError> {
        Err(unused())
    }

    async fn external_import_state(
        &self,
        _: &SessionId,
        _: &str,
    ) -> Result<ExternalImportState, SessionStoreError> {
        Err(unused())
    }

    async fn commit_external_import(
        &self,
        _: &SessionId,
        _: ExternalImportCommit,
    ) -> Result<Option<SessionPosition>, SessionStoreError> {
        Err(unused())
    }

    async fn read_external_import_item(
        &self,
        _: &SessionId,
        _: &str,
        _: &str,
        _: u64,
        _: usize,
    ) -> Result<Vec<u8>, SessionStoreError> {
        Err(unused())
    }
}

fn user_entry(content_ref: BlobRef) -> ContextEntry {
    ContextEntry {
        key: None,
        entry_id: ContextEntryId::new(1),
        kind: ContextEntryKind::Message {
            role: ContextMessageRole::User,
        },
        source: ContextEntrySource::RunInput {
            run_id: RunId::new(1),
            input_index: 0,
        },
        content: ContentRef::text(content_ref),
        preview: None,
        origin: None,
        provenance_ref: None,
        token_estimate: None,
        supersedes: None,
    }
}

fn generation_request(api_kind: ProviderApiKind, user: BlobRef) -> LlmGenerationRequest {
    LlmGenerationRequest {
        session_id: SessionId::new("provider-streaming"),
        run_id: RunId::new(1),
        turn_id: TurnId::new(1),
        request: LlmRequest {
            code_mode: None,
            model: ModelSelection {
                api_kind: api_kind.clone(),
                provider_id: match api_kind {
                    ProviderApiKind::AnthropicMessages => "anthropic",
                    _ => "openai",
                }
                .to_owned(),
                model: "compatible-model".to_owned(),
            },
            request_fingerprint: "test".to_owned(),
            context: ContextSnapshot {
                api_kind,
                context_revision: 1,
                entries: vec![user_entry(user)],
                token_estimate: None,
            },
            tools: Vec::new(),
            tool_choice: None,
            output_limit: Some(64),
            reasoning_effort: None,
            parallel_tool_use: None,
            processing_tier: None,
            compaction: None,
            params: None,
            input_types: None,
        },
    }
}

/// Run one generation against `replies`, with or without a preview store,
/// and return its result and the request bodies the provider received.
async fn generate(
    api_kind: ProviderApiKind,
    replies: Vec<Reply>,
    drafts: Option<Arc<RecordingDrafts>>,
) -> (LlmGenerationResult, Vec<Value>) {
    let blobs = Arc::new(InMemoryBlobStore::new());
    let user = blobs.insert_text("what is the weather in Zurich?").await;
    let (base_url, server) = scripted_server(replies).await;
    let adapter: Arc<dyn LlmGenerationAdapter> = match api_kind {
        ProviderApiKind::AnthropicMessages => {
            let mut config = am::Config::new("test-key");
            config.base_url = base_url;
            Arc::new(AnthropicMessagesLlmAdapter::new(
                Arc::new(am::Client::new(config).expect("client")),
                blobs,
            ))
        }
        ProviderApiKind::OpenAiCompletions => {
            let mut config = oai_c::Config::new("test-key");
            config.base_url = base_url;
            Arc::new(OpenAiCompletionsLlmAdapter::new(
                Arc::new(oai_c::Client::new(config).expect("client")),
                blobs,
            ))
        }
        ProviderApiKind::OpenAiResponses => {
            let mut config = oai::Config::new("test-key");
            config.base_url = base_url;
            Arc::new(OpenAiResponsesLlmAdapter::new(
                Arc::new(oai::Client::new(config).expect("client")),
                blobs,
            ))
        }
    };
    let mut runtime = LlmRuntime::new(
        LlmAdapterRegistry::new().with_generation_adapter(api_kind.clone(), adapter),
    );
    if let Some(drafts) = drafts {
        runtime = runtime.with_draft_store(drafts);
    }
    let result = runtime
        .generate(generation_request(api_kind, user))
        .await
        .expect("generation");
    let requests = server.await.expect("server");
    (result, requests)
}

/// Everything a streamed and a non-streamed generation must agree on. The
/// facts' timings are measured, not reported, and so may differ.
fn assert_same_commit(streamed: &LlmGenerationResult, whole: &LlmGenerationResult) {
    assert_eq!(streamed.status, LlmGenerationStatus::Succeeded);
    assert_eq!(streamed.status, whole.status);
    assert_eq!(streamed.failure_ref, whole.failure_ref);
    assert!(!streamed.context_entries.is_empty());
    assert_eq!(streamed.context_entries, whole.context_entries);
    assert_eq!(streamed.facts.finish, whole.facts.finish);
    assert_eq!(streamed.facts.usage, whole.facts.usage);
    assert_eq!(
        streamed.facts.provider_response_id,
        whole.facts.provider_response_id
    );
    assert_eq!(streamed.facts.tool_calls, whole.facts.tool_calls);
}

/// The text each preview item received, in write order, after checking every
/// write belongs to the first attempt of the turn and begins it.
fn previewed(writes: &[DraftWrite]) -> Vec<(String, DraftItemKind, String)> {
    let source = DraftSource::Native {
        run_id: 1,
        turn_id: 1,
        attempt: 1,
    };
    assert_eq!(
        writes.first(),
        Some(&DraftWrite::Begin(source.clone())),
        "{writes:?}"
    );
    let mut items: Vec<(String, DraftItemKind, String)> = Vec::new();
    for write in &writes[1..] {
        let DraftWrite::Append(write_source, block) = write else {
            panic!("the attempt began twice: {writes:?}");
        };
        assert_eq!(write_source, &source);
        match items.iter_mut().find(|(id, _, _)| *id == block.item_id) {
            Some((_, kind, text)) => {
                assert_eq!(*kind, block.kind);
                assert_eq!(block.offset as usize, text.len(), "appends are contiguous");
                text.push_str(&block.text);
            }
            None => {
                assert_eq!(block.offset, 0, "an item starts at its first byte");
                items.push((block.item_id.clone(), block.kind, block.text.clone()));
            }
        }
    }
    items
}

fn anthropic_message(id: &str, stop_reason: &str, content: Value, output_tokens: u64) -> Value {
    json!({
        "id": id, "type": "message", "role": "assistant", "model": "compatible-model",
        "content": content,
        "stop_reason": stop_reason, "stop_sequence": null,
        "usage": {"input_tokens": 9, "output_tokens": output_tokens}
    })
}

fn anthropic_start(id: &str) -> Value {
    json!({"type": "message_start", "message": {
        "id": id, "type": "message", "role": "assistant", "model": "compatible-model",
        "content": [], "usage": {"input_tokens": 9, "output_tokens": 1}
    }})
}

fn anthropic_text_delta(index: u64, text: &str) -> Value {
    json!({"type": "content_block_delta", "index": index,
        "delta": {"type": "text_delta", "text": text}})
}

fn anthropic_end(stop_reason: &str, output_tokens: u64) -> Vec<Value> {
    vec![
        json!({"type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": null},
            "usage": {"output_tokens": output_tokens}}),
        json!({"type": "message_stop"}),
    ]
}

#[tokio::test(flavor = "current_thread")]
async fn anthropic_stream_commits_the_whole_message_and_previews_its_text() {
    let (whole, _) = generate(
        ProviderApiKind::AnthropicMessages,
        vec![Reply::Json(anthropic_message(
            "msg_1",
            "tool_use",
            json!([
                {"type": "text", "text": "Let me check the weather."},
                {"type": "tool_use", "id": "toolu_1", "name": "get_weather",
                    "input": {"city": "Zurich"}}
            ]),
            30,
        ))],
        None,
    )
    .await;

    let before_pause = typed_events(&[
        anthropic_start("msg_1"),
        json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        anthropic_text_delta(0, "Let me "),
    ]);
    let mut rest = vec![
        anthropic_text_delta(0, "check the weather."),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {
            "type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {}
        }}),
        json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": "{\"city\":"}}),
        json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": "\"Zurich\"}"}}),
        json!({"type": "content_block_stop", "index": 1}),
    ];
    rest.extend(anthropic_end("tool_use", 30));
    let drafts = Arc::new(RecordingDrafts::default());
    let (streamed, requests) = generate(
        ProviderApiKind::AnthropicMessages,
        vec![Reply::Stream(vec![before_pause, typed_events(&rest)])],
        Some(drafts.clone()),
    )
    .await;

    assert_eq!(requests[0]["stream"], json!(true));
    assert_same_commit(&streamed, &whole);
    let call = &streamed.facts.tool_calls[0];
    assert_eq!(call.tool_name.as_str(), "get_weather");
    assert_eq!(
        previewed(&drafts.writes()),
        [(
            "call-0-block-0".to_owned(),
            DraftItemKind::Assistant,
            "Let me ".to_owned()
        )]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn anthropic_paused_turn_previews_each_call_under_its_own_items() {
    let (whole, _) = generate(
        ProviderApiKind::AnthropicMessages,
        vec![
            Reply::Json(anthropic_message(
                "msg_paused",
                "pause_turn",
                json!([{"type": "text", "text": "Searching first."}]),
                4,
            )),
            Reply::Json(anthropic_message(
                "msg_done",
                "end_turn",
                json!([{"type": "text", "text": "Found it."}]),
                3,
            )),
        ],
        None,
    )
    .await;

    let call = |id: &str, first: &str, second: &str, stop: &str, tokens: u64| {
        let before = typed_events(&[
            anthropic_start(id),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": ""}}),
            anthropic_text_delta(0, first),
        ]);
        let mut rest = vec![
            anthropic_text_delta(0, second),
            json!({"type": "content_block_stop", "index": 0}),
        ];
        rest.extend(anthropic_end(stop, tokens));
        Reply::Stream(vec![before, typed_events(&rest)])
    };
    let drafts = Arc::new(RecordingDrafts::default());
    let (streamed, requests) = generate(
        ProviderApiKind::AnthropicMessages,
        vec![
            call("msg_paused", "Searching", " first.", "pause_turn", 4),
            call("msg_done", "Found", " it.", "end_turn", 3),
        ],
        Some(drafts.clone()),
    )
    .await;

    assert_eq!(requests.len(), 2, "the paused turn is continued once");
    assert!(
        requests
            .iter()
            .all(|request| request["stream"] == json!(true))
    );
    assert_same_commit(&streamed, &whole);
    // Block indices restart with every call; the preview items do not.
    // The first call's tail is published during the continued call's pause.
    assert_eq!(
        previewed(&drafts.writes()),
        [
            (
                "call-0-block-0".to_owned(),
                DraftItemKind::Assistant,
                "Searching first.".to_owned()
            ),
            (
                "call-1-block-0".to_owned(),
                DraftItemKind::Assistant,
                "Found".to_owned()
            ),
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn completions_stream_commits_the_whole_completion_and_previews_its_text() {
    let (whole, _) = generate(
        ProviderApiKind::OpenAiCompletions,
        vec![Reply::Json(json!({
            "id": "c1", "object": "chat.completion", "created": 7, "model": "compatible-model",
            "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": "Let me check.",
                "tool_calls": [{"id": "call_1", "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"city\":\"Zurich\"}"}}]
            }}],
            "usage": {"prompt_tokens": 9, "completion_tokens": 12, "total_tokens": 21}
        }))],
        None,
    )
    .await;

    let chunk = |choices: Value| {
        json!({"id": "c1", "object": "chat.completion.chunk", "created": 7,
            "model": "compatible-model", "choices": choices})
    };
    let before_pause = data_events(&[chunk(json!([{"index": 0, "delta": {
        "role": "assistant", "content": "Let me "
    }}]))]);
    // Tool-call fragments as compatible providers send them: only the first
    // names the call, and none says it is a function.
    let mut rest = data_events(&[
        chunk(
            json!([{"index": 0, "delta": {"content": "check.", "tool_calls": [
                {"index": 0, "id": "call_1", "function": {"name": "get_weather", "arguments": ""}}
            ]}}]),
        ),
        chunk(json!([{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "function": {"arguments": "{\"city\":"}}
        ]}}])),
        chunk(json!([{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "function": {"arguments": "\"Zurich\"}"}}
        ]}, "finish_reason": "tool_calls"}])),
        json!({"id": "c1", "object": "chat.completion.chunk", "created": 7,
            "model": "compatible-model", "choices": [],
            "usage": {"prompt_tokens": 9, "completion_tokens": 12, "total_tokens": 21}}),
    ]);
    rest.push_str("data: [DONE]\n\n");
    let drafts = Arc::new(RecordingDrafts::default());
    let (streamed, requests) = generate(
        ProviderApiKind::OpenAiCompletions,
        vec![Reply::Stream(vec![before_pause, rest])],
        Some(drafts.clone()),
    )
    .await;

    assert_eq!(requests[0]["stream"], json!(true));
    assert_eq!(
        requests[0]["stream_options"]["include_usage"],
        json!(true),
        "usage arrives only when the request asks for it"
    );
    assert_same_commit(&streamed, &whole);
    let call = &streamed.facts.tool_calls[0];
    assert_eq!(call.tool_name.as_str(), "get_weather");
    assert!(streamed.facts.usage.is_some());
    assert_eq!(
        previewed(&drafts.writes()),
        [(
            "message".to_owned(),
            DraftItemKind::Assistant,
            "Let me ".to_owned()
        )]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn responses_stream_commits_the_terminal_response_and_previews_its_text() {
    let response = json!({
        "id": "resp_1", "object": "response", "status": "completed",
        "model": "compatible-model",
        "output": [
            {"id": "msg_1", "type": "message", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "Let me check.", "annotations": []}]},
            {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                "name": "get_weather", "arguments": "{\"city\":\"Zurich\"}", "status": "completed"}
        ],
        "usage": {"input_tokens": 9, "output_tokens": 12, "total_tokens": 21}
    });
    let (whole, _) = generate(
        ProviderApiKind::OpenAiResponses,
        vec![Reply::Json(response.clone())],
        None,
    )
    .await;

    let mut created = response.clone();
    created["status"] = json!("in_progress");
    created["output"] = json!([]);
    created["usage"] = Value::Null;
    let before_pause = typed_events(&[
        json!({"type": "response.created", "sequence_number": 0, "response": created}),
        json!({"type": "response.output_item.added", "sequence_number": 1, "output_index": 0,
            "item": {"id": "msg_1", "type": "message", "role": "assistant",
                "status": "in_progress", "content": []}}),
        json!({"type": "response.output_text.delta", "sequence_number": 2, "item_id": "msg_1",
            "output_index": 0, "content_index": 0, "delta": "Let me "}),
    ]);
    let rest = typed_events(&[
        json!({"type": "response.output_text.delta", "sequence_number": 3, "item_id": "msg_1",
            "output_index": 0, "content_index": 0, "delta": "check."}),
        json!({"type": "response.output_item.added", "sequence_number": 4, "output_index": 1,
            "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1",
                "name": "get_weather", "arguments": "", "status": "in_progress"}}),
        json!({"type": "response.function_call_arguments.delta", "sequence_number": 5,
            "item_id": "fc_1", "output_index": 1, "delta": "{\"city\":\"Zurich\"}"}),
        json!({"type": "response.completed", "sequence_number": 6, "response": response}),
    ]);
    let drafts = Arc::new(RecordingDrafts::default());
    let (streamed, requests) = generate(
        ProviderApiKind::OpenAiResponses,
        vec![Reply::Stream(vec![before_pause, rest])],
        Some(drafts.clone()),
    )
    .await;

    assert_eq!(requests[0]["stream"], json!(true));
    assert_same_commit(&streamed, &whole);
    let call = &streamed.facts.tool_calls[0];
    assert_eq!(call.tool_name.as_str(), "get_weather");
    assert_eq!(
        previewed(&drafts.writes()),
        [(
            "msg_1".to_owned(),
            DraftItemKind::Assistant,
            "Let me ".to_owned()
        )]
    );
}
