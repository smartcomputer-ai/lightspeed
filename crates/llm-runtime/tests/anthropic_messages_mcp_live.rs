//! Live harness-loop test for direct remote MCP through the Anthropic MCP
//! connector: the harness session carries a `RemoteMcp` tool spec, the adapter
//! lowers it into the request-level `mcp_servers` field, and the connector's
//! `mcp_tool_use`/`mcp_tool_result` blocks come back as provider-opaque
//! context without any Lightspeed tool events.

use std::{collections::BTreeMap, sync::Arc};

use harness::{
    ContextConfig, ContextEntryInput, ContextEntryKind, ContextMessageRole, CoreAgentCommand,
    CoreAgentEvent, ModelSelection, ProviderApiKind, RemoteMcpApprovalPolicy, RemoteMcpToolSpec,
    RunConfig, RunStatus, SessionConfig, SessionId, ToolId, ToolKind, ToolParallelism, ToolSpec,
    storage::{BlobStore, CreateSession, InMemoryBlobStore, InMemorySessionStore, SessionStore},
};
use llm_clients::anthropic::messages::{ANTHROPIC_MCP_BETA, Client};
use llm_runtime::{
    AnthropicMessagesLlmAdapter, LlmAdapterRegistry, LlmRuntime, McpInventoryError,
    McpInventoryResolver, RuntimeMcpTool, secrets::AbsentSecretResolver,
};
use serde_json::Value;
use test_support::{DriveCommand, RunnerQuiescence, RunnerStores, SessionRunner};

mod support;

use support::anthropic_messages_live_model as live_model;

use support::retrying_anthropic_messages_client;

const MCP_TEST_SERVER_URL: &str = "https://mcpplaygroundonline.com/mcp-stateless-server";
const MCP_TEST_TOOL: &str = "which_protocol_era";

/// Points the provider-hosted tool at the public test server, standing in for a
/// server's live record.
struct PlaygroundServer;

#[async_trait::async_trait]
impl McpInventoryResolver for PlaygroundServer {
    async fn list_tools(
        &self,
        _spec: &RemoteMcpToolSpec,
    ) -> Result<Vec<RuntimeMcpTool>, McpInventoryError> {
        Ok(Vec::new())
    }

    async fn server_url(&self, _server_id: &str) -> Result<Option<String>, McpInventoryError> {
        Ok(Some(MCP_TEST_SERVER_URL.to_owned()))
    }
}

fn live_client() -> Client {
    let mut config = support::anthropic_messages_live_config();
    config.beta_headers = vec![ANTHROPIC_MCP_BETA.to_string()];
    Client::new(config).expect("Anthropic Messages client")
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ANTHROPIC_API_KEY and public MCP server access (costs real money)"]
async fn anthropic_messages_live_core_session_uses_public_remote_mcp() {
    let sessions = Arc::new(InMemorySessionStore::new());
    let blobs = Arc::new(InMemoryBlobStore::new());
    let session_id = SessionId::new("session-live-anthropic-mcp-playground");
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

    let model = ModelSelection {
        api_kind: ProviderApiKind::AnthropicMessages,
        provider_id: "anthropic".to_string(),
        model: live_model(),
    };
    let llm = Arc::new(LlmRuntime::new(
        LlmAdapterRegistry::new().with_generation_adapter(
            ProviderApiKind::AnthropicMessages,
            Arc::new(
                AnthropicMessagesLlmAdapter::new(
                    retrying_anthropic_messages_client(live_client()),
                    blobs.clone(),
                )
                .with_thinking_prefix_mismatch(llm_runtime::ThinkingPrefixMismatch::Error)
                .with_mcp_inventory_resolver(Arc::new(PlaygroundServer))
                .with_secret_resolver(Arc::new(AbsentSecretResolver)),
            ),
        ),
    ));
    let stores = RunnerStores::new(sessions.clone(), blobs.clone());
    let runner = SessionRunner::new(stores, llm);

    runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 10,
            command: CoreAgentCommand::OpenSession {
                config: session_config(model),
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
                tools: remote_mcp_tools(),
            },
            max_steps: None,
        })
        .await
        .expect("replace tools");

    let input_ref = blobs
        .put_bytes(
            format!(
                "Use the remote MCP server named playground. Call its {MCP_TEST_TOOL} tool \
                 with an empty JSON object. After the tool returns, reply exactly \
                 PROTOCOL_ERA=<the era returned by the tool>, substituting the value."
            )
            .into_bytes(),
        )
        .await
        .expect("write prompt");
    let outcome = runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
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
                        content: harness::ContentRef {
                            content_ref: input_ref,
                            media_type: None,
                            provider_kind: None,
                        },
                        preview: None,
                        origin: None,
                        provenance_ref: None,
                        token_estimate: None,
                    }],
                },
                run_config: run_config(),
                model_facts: Default::default(),
            }),
            max_steps: Some(32),
        })
        .await
        .expect("drive live MCP run");

    assert_eq!(outcome.quiescence, RunnerQuiescence::Idle);
    assert_eq!(
        outcome.state.runs.finished[0].status,
        RunStatus::Completed,
        "{}",
        run_failure_text(blobs.as_ref(), &outcome.state).await
    );
    assert!(
        !outcome
            .emitted_entries
            .iter()
            .any(|entry| matches!(entry.event, CoreAgentEvent::Tool(_))),
        "direct remote MCP must not create Lightspeed tool events"
    );

    let mcp_items = mcp_context_items(blobs.as_ref(), &outcome.emitted_entries).await;
    assert!(
        !mcp_items.is_empty(),
        "expected Anthropic MCP connector context items"
    );
    let tool_search_items =
        tool_search_context_items(blobs.as_ref(), &outcome.emitted_entries).await;
    assert!(
        tool_search_items.iter().any(|item| {
            item["type"] == "server_tool_use" && item["name"] == "tool_search_tool_bm25"
        }),
        "expected Anthropic BM25 tool-search call; items={tool_search_items:?}"
    );
    assert!(
        tool_search_items
            .iter()
            .any(|item| item["type"] == "tool_search_tool_result"),
        "expected Anthropic tool-search result; items={tool_search_items:?}"
    );
    let era = protocol_era(&mcp_items)
        .unwrap_or_else(|| panic!("expected Anthropic MCP protocol era; items={mcp_items:?}"));
    let assistant = assistant_text(blobs.as_ref(), &outcome.emitted_entries).await;
    assert!(
        assistant.contains(&format!("PROTOCOL_ERA={era}")),
        "assistant did not report protocol era; assistant={assistant:?}"
    );
}

fn protocol_era(items: &[Value]) -> Option<&'static str> {
    ["modern", "legacy"]
        .into_iter()
        .find(|era| items.iter().any(|item| item.to_string().contains(era)))
}

fn remote_mcp_tools() -> BTreeMap<ToolId, ToolSpec> {
    let tool = ToolSpec {
        id: ToolId::new("mcp_playground"),
        execution: Default::default(),
        kind: ToolKind::RemoteMcp(RemoteMcpToolSpec {
            environment: None,
            server_id: "playground".to_string(),
            record_revision: 1,
            server_label: "playground".to_string(),
            description_ref: None,
            allowed_tools: Some(vec![MCP_TEST_TOOL.to_string()]),
            execution: harness::RemoteMcpExecution::Provider,
            exposure: harness::RemoteMcpExposure::Inject,
            approval: RemoteMcpApprovalPolicy::Never,
            defer_loading: Some(true),
        }),
        parallelism: ToolParallelism::ParallelSafe,
    };
    BTreeMap::from([(tool.id.clone(), tool)])
}

fn session_config(model: ModelSelection) -> SessionConfig {
    SessionConfig {
        model,
        generation: harness::GenerationConfig {
            max_output_tokens: Some(4096),
            reasoning_effort: None,
            tool_choice: None,
            parallel_tool_use: None,
            processing_tier: None,
        },
        limits: Default::default(),
        context: ContextConfig {
            input_limit_tokens: None,
            compaction: None,
        },
        features: Default::default(),
    }
}

fn run_config() -> RunConfig {
    RunConfig {
        max_turns: None,
        reasoning_effort: None,
        parallel_tool_use: None,
        processing_tier: None,
        model_override: None,
        max_output_tokens: None,
        tool_choice: None,
    }
}

async fn assistant_text(blobs: &dyn BlobStore, entries: &[harness::CoreAgentEntry]) -> String {
    let mut text = String::new();
    for entry in entries {
        if let CoreAgentEvent::Context(harness::ContextEvent::EntriesApplied { entries, .. }) =
            &entry.event
        {
            for item in entries {
                if matches!(
                    item.kind,
                    harness::ContextEntryKind::Message {
                        role: harness::ContextMessageRole::Assistant
                    }
                ) {
                    text.push_str(&support::content_text(blobs, &item.content).await);
                    text.push('\n');
                }
            }
        }
    }
    text
}

async fn mcp_context_items(
    blobs: &dyn BlobStore,
    entries: &[harness::CoreAgentEntry],
) -> Vec<Value> {
    let mut items = Vec::new();
    for entry in entries {
        if let CoreAgentEvent::Context(harness::ContextEvent::EntriesApplied { entries, .. }) =
            &entry.event
        {
            for item in entries {
                if matches!(
                    item.content.provider_kind.as_deref(),
                    Some(
                        llm_clients::content::ANTHROPIC_MESSAGES_MCP_TOOL_USE_PROVIDER_KIND
                            | llm_clients::content::ANTHROPIC_MESSAGES_MCP_TOOL_RESULT_PROVIDER_KIND
                    )
                ) {
                    let bytes = blobs
                        .read_bytes(&item.content.content_ref)
                        .await
                        .expect("MCP context bytes");
                    items.push(serde_json::from_slice(&bytes).expect("MCP context JSON"));
                }
            }
        }
    }
    items
}

async fn tool_search_context_items(
    blobs: &dyn BlobStore,
    entries: &[harness::CoreAgentEntry],
) -> Vec<Value> {
    let mut items = Vec::new();
    for entry in entries {
        if let CoreAgentEvent::Context(harness::ContextEvent::EntriesApplied { entries, .. }) =
            &entry.event
        {
            for item in entries {
                if matches!(
                    item.content.provider_kind.as_deref(),
                    Some(
                        llm_clients::content::ANTHROPIC_MESSAGES_SERVER_TOOL_USE_PROVIDER_KIND
                            | llm_clients::content::ANTHROPIC_MESSAGES_SERVER_TOOL_RESULT_PROVIDER_KIND
                    )
                ) {
                    let bytes = blobs
                        .read_bytes(&item.content.content_ref)
                        .await
                        .expect("tool-search context bytes");
                    items.push(serde_json::from_slice(&bytes).expect("tool-search context JSON"));
                }
            }
        }
    }
    items
}

async fn run_failure_text(blobs: &dyn BlobStore, state: &harness::CoreAgentState) -> String {
    let Some(run) = state.runs.finished.first() else {
        return "run did not complete".to_owned();
    };
    let Some(failure) = run.failure.as_ref() else {
        return format!("run status was {:?}", run.status);
    };
    let Some(message_ref) = failure.message_ref.as_ref() else {
        return format!("run failed without message: {:?}", failure.kind);
    };
    blobs
        .read_text(message_ref)
        .await
        .unwrap_or_else(|error| format!("failed to read failure message {message_ref}: {error}"))
}
