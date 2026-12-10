//! A model's malformed tool call, through a whole session: the real Chat
//! Completions adapter, the harness, and the inline tool runtime.
//!
//! Self-hosted models can send tool-call arguments that are not a JSON object.
//! Qwen behind a vLLM XML tool parser sent the arguments below in production.
//! Servers that render history through a chat template refuse any request that
//! replays such a call. The fake here does the same, so a session that replays
//! the call as sent fails as it did in production.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use harness::{
    ContextConfig, ContextEntryInput, ContextEntryKind, ContextMessageRole, CoreAgentCommand,
    ModelSelection, ProviderApiKind, RunConfig, RunStatus, SessionConfig, SessionId,
    storage::{BlobStore, CreateSession, InMemoryBlobStore, InMemorySessionStore, SessionStore},
};
use llm_clients::{
    ApiResponse, EndpointOverride, HeaderSnapshot, LlmApiError, ProviderFailureKind,
    ProviderHttpError, RequestAuth,
    openai::completions::{Completion, CompletionMessageContent, CreateCompletionRequest},
};
use llm_runtime::{
    LlmAdapterRegistry, LlmRuntime, OpenAiCompletionsApi, OpenAiCompletionsLlmAdapter,
};
use serde_json::{Value, json};
use test_support::{DriveCommand, RunnerQuiescence, RunnerStores, SessionRunner};
use tools::{
    limits::ToolLimits,
    runtime::{InlineToolRuntime, ToolCatalog},
    toolset::{ToolsetConfig, register_toolset},
};

const MALFORMED: &str = r#"{"jql\n</parameter": "", "key\n</parameter": "#;

/// Answers with one malformed call, then with text, and refuses any request that
/// replays a call whose arguments are not one JSON object, as vLLM does.
#[derive(Default)]
struct StrictTemplateServer {
    requests: Mutex<Vec<CreateCompletionRequest>>,
}

#[async_trait]
impl OpenAiCompletionsApi for StrictTemplateServer {
    async fn create(
        &self,
        request: CreateCompletionRequest,
        _auth: Option<RequestAuth<'_>>,
        _endpoint: Option<&EndpointOverride>,
    ) -> Result<ApiResponse<Completion>, LlmApiError> {
        let turn = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request.clone());
            requests.len()
        };
        for call in request
            .messages
            .iter()
            .flat_map(|message| message.tool_calls.iter().flatten())
        {
            let arguments = call
                .function
                .as_ref()
                .and_then(|function| function.arguments.as_deref())
                .unwrap_or_default();
            if let Err(error) = serde_json::from_str::<serde_json::Map<String, Value>>(arguments) {
                return Err(LlmApiError::from(ProviderHttpError {
                    api_kind: "openai:completions".to_owned(),
                    status: 400,
                    kind: ProviderFailureKind::InvalidRequest,
                    message: format!("OpenAIException - {error}"),
                    error_code: None,
                    error_type: Some("BadRequestError".to_owned()),
                    retryable: false,
                    retry_after: None,
                    raw_json: None,
                    raw_text: None,
                    headers: HeaderSnapshot::default(),
                }));
            }
        }
        let message = match turn {
            1 => json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "chatcmpl-tool-malformed",
                    "type": "function",
                    "function": { "name": "blob_info", "arguments": MALFORMED }
                }]
            }),
            2 => json!({ "role": "assistant", "content": "I sent malformed arguments." }),
            _ => panic!("the run asked for a third generation"),
        };
        let finish = if turn == 1 { "tool_calls" } else { "stop" };
        let raw = json!({
            "id": format!("chatcmpl-{turn}"),
            "choices": [{ "index": 0, "finish_reason": finish, "message": message }]
        });
        Ok(ApiResponse {
            parsed: serde_json::from_value(raw.clone()).expect("completion"),
            raw_json: raw,
            status: 200,
            headers: HeaderSnapshot::default(),
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn run_continues_after_the_model_sends_arguments_that_are_not_an_object() {
    let sessions = Arc::new(InMemorySessionStore::new());
    let blobs = Arc::new(InMemoryBlobStore::new());
    let session_id = SessionId::new("session-malformed-arguments");
    sessions
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: session_id.clone(),
            display_name: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create session");

    let server = Arc::new(StrictTemplateServer::default());
    let llm = Arc::new(LlmRuntime::new(
        LlmAdapterRegistry::new().with_generation_adapter(
            ProviderApiKind::OpenAiCompletions,
            Arc::new(OpenAiCompletionsLlmAdapter::new(
                server.clone(),
                blobs.clone(),
            )),
        ),
    ));
    let tools = Arc::new(InlineToolRuntime::with_contexts_and_blob_store(
        None,
        None,
        blobs.clone(),
        ToolLimits::default(),
        ToolCatalog::default(),
    ));
    let runner =
        SessionRunner::new(RunnerStores::new(sessions, blobs.clone()), llm).with_tools(tools);

    runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 10,
            command: CoreAgentCommand::OpenSession {
                config: SessionConfig {
                    model: ModelSelection {
                        api_kind: ProviderApiKind::OpenAiCompletions,
                        provider_id: "openai".to_owned(),
                        model: "qwen3-6-35b-a3b".to_owned(),
                    },
                    generation: Default::default(),
                    limits: Default::default(),
                    context: ContextConfig {
                        input_limit_tokens: None,
                        compaction: None,
                    },
                    features: Default::default(),
                },
            },
            max_steps: None,
        })
        .await
        .expect("open session");
    runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 11,
            command: CoreAgentCommand::ReplaceTools {
                expected_revision: Some(0),
                tools: register_toolset(&ToolsetConfig::empty())
                    .expect("toolset")
                    .tools,
            },
            max_steps: None,
        })
        .await
        .expect("replace tools");

    let input_ref = blobs
        .put_bytes(b"Describe the blob you were given.".to_vec())
        .await
        .expect("input");
    let outcome = runner
        .drive_command(DriveCommand {
            session_id,
            observed_at_ms: 20,
            command: CoreAgentCommand::RequestRun(harness::RunRequestCommand {
                requested_by: None,
                notify_on_terminal: Vec::new(),
                submission_id: None,
                source: harness::RunRequestSource::Input {
                    input: vec![ContextEntryInput {
                        kind: ContextEntryKind::Message {
                            role: ContextMessageRole::User,
                        },
                        content: harness::ContentRef::text(input_ref),
                        preview: None,
                        origin: None,
                        provenance_ref: None,
                        token_estimate: None,
                    }],
                },
                run_config: RunConfig {
                    max_turns: None,
                    reasoning_effort: None,
                    parallel_tool_use: None,
                    processing_tier: None,
                    model_override: None,
                    max_output_tokens: None,
                    tool_choice: None,
                },
                model_facts: Default::default(),
            }),
            max_steps: Some(64),
        })
        .await
        .expect("drive run");

    assert_eq!(outcome.quiescence, RunnerQuiescence::Idle);
    let run = &outcome.state.runs.finished[0];
    let failure = match run.failure.as_ref().and_then(|f| f.message_ref.as_ref()) {
        Some(message_ref) => blobs.read_text(message_ref).await.unwrap_or_default(),
        None => String::new(),
    };
    assert_eq!(
        run.status,
        RunStatus::Completed,
        "{:?}: {failure}",
        run.failure
    );

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let second = &requests[1].messages;
    let replayed = second
        .iter()
        .flat_map(|message| message.tool_calls.iter().flatten())
        .map(|call| call.function.as_ref().unwrap().arguments.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(replayed, [Some("{}")]);

    // The tool never ran: the model reads why, with what it sent.
    let result = second
        .iter()
        .find(|message| message.role == "tool")
        .and_then(|message| match &message.content {
            Some(CompletionMessageContent::Text(text)) => Some(text.as_str()),
            _ => None,
        })
        .expect("tool result message");
    assert!(
        result.contains("Tool arguments must be one JSON object, but these are not valid JSON"),
        "{result}"
    );
    assert!(result.contains("the tool was not called"), "{result}");
    assert!(result.contains(MALFORMED), "{result}");
}
