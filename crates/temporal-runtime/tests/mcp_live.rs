//! End-to-end MCP acceptance coverage over a real Temporal worker and local
//! Stateless Streamable HTTP servers. Provider-hosted MCP has separate live
//! suites in `llm-runtime`; this suite owns Lightspeed runtime execution and
//! the universe/session control plane.

mod support;

use api::VaultApiService as _;
use std::{collections::BTreeSet, path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use api::{
    AgentApiService, FeaturesConfig, InputItem, InteractionAction, InteractionResponseInput,
    InteractionResponseStatus, InteractionsRespondParams, McpServerAttachment,
    McpServerDeleteParams, McpServerInput, McpServerListParams, McpServerPutParams,
    McpServerReadParams, McpServerStatus, McpServerToolsDiscoverParams,
    McpServerToolsDiscoverResponse, RemoteMcpApprovalPolicy, RemoteMcpExecution, RemoteMcpExposure,
    RunStartParams, RunStartSource, SessionConfig, SessionConfigPutParams, SessionEventsReadParams,
    SessionReadParams, SessionStartParams, TimersFeature,
};
use api_projection::model_to_api;
use async_trait::async_trait;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use harness::{
    ContextEntryInput, ContextEntryKind, ContextMessageRole, CoreAgentIoError, CoreAgentLlm,
    CoreAgentTools, InteractionContinuation, InteractionSubject, LlmFinish, LlmGenerationFacts,
    LlmGenerationRequest, LlmGenerationResult, LlmGenerationStatus, ObservedApprovalRequest,
    ObservedToolCall, SessionId, ToolCallId, ToolKind, ToolName, storage::BlobStore,
};
use serde_json::{Value, json};
use support::live::{
    LIVE_TEST_LOCK, fake_worker_activities, final_assistant_text, live_universe_id,
    live_workflow_handle, read_run, read_session_view, require_storage_live_env,
    run_with_live_worker, wait_for_terminal_run,
};
use temporal_runtime::{
    gateway::{DEFAULT_MAX_REQUEST_BODY_BYTES, GatewayAgentApi, GatewayState, gateway_router},
    pg_store_from_env,
    worker::{ActivityState, FakeTools, SessionTools, WorkerActivities},
};
use temporalio_client::{Client, WorkflowTerminateOptions};
use tokio::sync::Mutex;
use tools::concurrency::{AWAIT_TOOL_NAME, SLEEP_TOOL_NAME};

const LARGE_TOOL_COUNT: usize = 45;
/// The binary assets the `rich` fixture tool returns; the model must see
/// both as media named by their handles.
const RICH_PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nrich-fixture-png";
const RICH_PDF_BYTES: &[u8] = b"%PDF-1.4 rich-fixture-pdf";
const LARGE_PAGE_SIZE: usize = 15;

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra and LIGHTSPEED_MCP_PRIVATE_NETWORKS allowing loopback"]
async fn mcp_live_runtime_configuration_and_server_size_matrix() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let fixture = LiveMcpFixture::start().await?;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let ids = MatrixServerIds {
        small: format!("small_{suffix}"),
        large: format!("large_{suffix}"),
        selected: format!("selected_{suffix}"),
    };
    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let llm = Arc::new(MatrixScriptedLlm {
        blobs: blobs.clone(),
        ids: ids.clone(),
    }) as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
    let state = ActivityState::from_pg_store(store.clone(), llm, tools)
        .with_runtime_mcp_from_pg_store(store)?;
    let activities = WorkerActivities::for_universe(live_universe_id()?, state);
    let fixture_for_client = fixture.clone();
    let ids_for_client = ids.clone();

    let result = run_with_live_worker(activities, move |client, task_queue, session_id| {
        run_matrix_client(
            client,
            task_queue,
            session_id,
            fixture_for_client,
            ids_for_client,
        )
    })
    .await;

    result?;
    fixture.assert_calls().await
}

#[derive(Clone)]
struct MatrixServerIds {
    small: String,
    large: String,
    selected: String,
}

#[derive(Clone)]
struct MatrixScriptedLlm {
    blobs: Arc<dyn BlobStore>,
    ids: MatrixServerIds,
}

#[async_trait]
impl CoreAgentLlm for MatrixScriptedLlm {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let latest = request
            .request
            .context
            .entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.kind {
                ContextEntryKind::ToolResult { call_id, .. } => Some((
                    call_id.as_str().to_owned(),
                    entry.content.content_ref.clone(),
                )),
                _ => None,
            });
        let Some((call_id, result_ref)) = latest else {
            return self
                .tool_call(
                    &request,
                    &format!("mcp_{}__echo", self.ids.small),
                    "matrix_inject_echo",
                    json!({"value": "hello"}),
                )
                .await;
        };
        let result = self.blobs.read_text(&result_ref).await.map_err(io_error)?;
        match call_id.as_str() {
            "matrix_inject_echo" => {
                require_contains(&result, "small-echo:hello", &call_id)?;
                self.tool_call(
                    &request,
                    &format!("mcp_{}__rich", self.ids.small),
                    "matrix_inject_rich",
                    json!({}),
                )
                .await
            }
            "matrix_inject_rich" => {
                require_contains(&result, "rich-text", &call_id)?;
                // The image and the PDF the tool returned are announced by
                // position and handle, and follow the result as media
                // entries the model can see; the audio clip is dropped with
                // a note.
                let png_handle =
                    harness::media::media_handle(&harness::BlobRef::from_bytes(RICH_PNG_BYTES));
                let pdf_handle =
                    harness::media::media_handle(&harness::BlobRef::from_bytes(RICH_PDF_BYTES));
                require_contains(
                    &result,
                    &format!("[image 1 · {png_handle} · image/png"),
                    &call_id,
                )?;
                require_contains(
                    &result,
                    &format!("[document 1 · {pdf_handle} · application/pdf · brief.pdf"),
                    &call_id,
                )?;
                require_contains(
                    &result,
                    "[audio 1 omitted: audio/wav is not supported]",
                    &call_id,
                )?;
                let media = request
                    .request
                    .context
                    .entries
                    .iter()
                    .filter(|entry| {
                        matches!(entry.source, harness::ContextEntrySource::Tool { .. })
                            && harness::media::is_media_content(&entry.content)
                    })
                    .map(|entry| {
                        (
                            harness::media::media_handle(&entry.content.content_ref),
                            entry.content.media_type.clone().unwrap_or_default(),
                            entry.preview.clone().unwrap_or_default(),
                        )
                    })
                    .collect::<Vec<_>>();
                if media
                    != vec![
                        (png_handle, "image/png".to_owned(), "[image]".to_owned()),
                        (
                            pdf_handle,
                            "application/pdf".to_owned(),
                            "[document: brief.pdf]".to_owned(),
                        ),
                    ]
                {
                    return Err(CoreAgentIoError::Failed {
                        message: format!(
                            "unexpected media entries after the rich result: {media:?}"
                        ),
                    });
                }
                self.tool_call(
                    &request,
                    "mcp_find_tools",
                    "matrix_browse_1",
                    json!({"server": self.ids.large}),
                )
                .await
            }
            "matrix_browse_1" => {
                let page = find_page(&result, "catalog_tool_000")?;
                let cursor =
                    page["nextCursor"]
                        .as_u64()
                        .ok_or_else(|| CoreAgentIoError::Failed {
                            message: format!("first MCP browse page did not continue: {result}"),
                        })?;
                self.tool_call(
                    &request,
                    "mcp_find_tools",
                    "matrix_browse_2",
                    json!({"server": self.ids.large, "cursor": cursor}),
                )
                .await
            }
            "matrix_browse_2" => {
                let page = find_page(&result, "catalog_tool_044")?;
                if !page["nextCursor"].is_null() {
                    return Err(CoreAgentIoError::Failed {
                        message: format!("second MCP browse page did not finish: {result}"),
                    });
                }
                self.tool_call(
                    &request,
                    "mcp_find_tools",
                    "matrix_oversized",
                    json!({"server": self.ids.large, "query": "catalog_tool_044"}),
                )
                .await
            }
            "matrix_oversized" => {
                let page = find_page(&result, "catalog_tool_044")?;
                let tool = page["tools"]
                    .as_array()
                    .and_then(|tools| tools.iter().find(|tool| tool["name"] == "catalog_tool_044"))
                    .ok_or_else(|| CoreAgentIoError::Failed {
                        message: format!("oversized MCP hit is absent: {result}"),
                    })?;
                if tool["truncated"].as_str().is_none()
                    || serde_json::to_vec(tool).map_err(io_error)?.len() > 8 * 1024
                {
                    return Err(CoreAgentIoError::Failed {
                        message: format!("oversized MCP hit was not bounded: {result}"),
                    });
                }
                self.tool_call(
                    &request,
                    "mcp_find_tools",
                    "matrix_detail",
                    json!({"server": self.ids.large, "names": ["catalog_tool_044"]}),
                )
                .await
            }
            "matrix_detail" => {
                let page = find_page(&result, "catalog_tool_044")?;
                let tool = &page["tools"][0];
                if tool.get("truncated").is_some()
                    || tool["description"].as_str().map(str::len) != Some(16_000)
                    || tool["inputSchema"]["properties"]["value"]["type"] != "string"
                {
                    return Err(CoreAgentIoError::Failed {
                        message: format!("MCP detail did not return the full definition: {result}"),
                    });
                }
                self.tool_call(
                    &request,
                    "mcp_find_tools",
                    "matrix_filtered",
                    json!({"server": self.ids.selected}),
                )
                .await
            }
            "matrix_filtered" => {
                assert_find_page(&result, 1, None, "catalog_tool_039")?;
                self.tool_call(
                    &request,
                    "mcp_find_tools",
                    "matrix_selected",
                    json!({"server": self.ids.selected, "query": "value"}),
                )
                .await
            }
            "matrix_selected" => {
                assert_find_page(&result, 1, None, "catalog_tool_039")?;
                require_contains(&result, "inputSchema", &call_id)?;
                self.tool_call(
                    &request,
                    "mcp_call",
                    "matrix_approved_call",
                    json!({
                        "server": self.ids.large,
                        "tool": "catalog_tool_039",
                        "arguments": {"value": "approved"}
                    }),
                )
                .await
            }
            "matrix_approved_call" => {
                require_contains(&result, "large-call:catalog_tool_039:approved", &call_id)?;
                self.final_result(&request, "runtime MCP matrix complete")
                    .await
            }
            other => Err(CoreAgentIoError::Failed {
                message: format!("unexpected MCP matrix tool result {other}: {result}"),
            }),
        }
    }
}

fn scripted_injected_tool(
    request: &LlmGenerationRequest,
    server_id: &str,
    remote: &str,
) -> Option<harness::CodeToolBinding> {
    request.request.tools.iter().find_map(|tool| {
        let ToolKind::RemoteMcp(spec) = &tool.kind else {
            return None;
        };
        if spec.server_id != server_id
            || spec.execution != harness::RemoteMcpExecution::Runtime
            || spec.exposure != harness::RemoteMcpExposure::Inject
            || spec
                .allowed_tools
                .as_ref()
                .is_some_and(|names| !names.iter().any(|name| name == remote))
        {
            return None;
        }
        let name =
            llm_runtime::injected_tool_name(&tool.id.as_wire_name(), &spec.server_label, remote)?;
        Some(harness::CodeToolBinding {
            tool_name: ToolName::new(name),
            target: harness::ResolvedToolTarget::Mcp {
                server_tool_id: tool.id.clone(),
                server_label: spec.server_label.clone(),
                remote_name: remote.into(),
            },
        })
    })
}

impl MatrixScriptedLlm {
    async fn tool_call(
        &self,
        request: &LlmGenerationRequest,
        tool: &str,
        call_id: &str,
        arguments: Value,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let arguments_ref = self
            .blobs
            .put_bytes(serde_json::to_vec(&arguments).map_err(io_error)?)
            .await
            .map_err(io_error)?;
        let call_id = ToolCallId::new(call_id);
        let tool_name = ToolName::new(tool);
        let binding = ["echo", "rich"]
            .into_iter()
            .filter_map(|remote| scripted_injected_tool(request, &self.ids.small, remote))
            .find(|binding| binding.tool_name == tool_name);
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: vec![ContextEntryInput {
                kind: ContextEntryKind::ToolCall {
                    call_id: call_id.clone(),
                    name: tool_name.clone(),
                },
                content: harness::ContentRef {
                    content_ref: arguments_ref.clone(),
                    media_type: Some("application/json".to_owned()),
                    provider_kind: Some("mcp-live-matrix".to_owned()),
                },
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: Some(format!("mcp-matrix-{}", request.turn_id.as_u64())),
                finish: LlmFinish::ToolCalls,
                usage: None,
                tool_calls: vec![ObservedToolCall {
                    call_id,
                    target: binding.map(|b| b.target).or_else(|| {
                        test_support::scripted_tool_id(request, tool_name.as_str()).map(Into::into)
                    }),
                    tool_name,
                    provider_kind: Some("mcp-live-matrix".to_owned()),
                    arguments_ref,
                    native_call_ref: None,
                }],
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        })
    }

    async fn final_result(
        &self,
        request: &LlmGenerationRequest,
        text: &str,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let content_ref = self
            .blobs
            .put_bytes(text.as_bytes().to_vec())
            .await
            .map_err(io_error)?;
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: vec![ContextEntryInput {
                kind: ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant,
                },
                content: harness::ContentRef {
                    content_ref,
                    media_type: Some("text/plain".to_owned()),
                    provider_kind: Some("mcp-live-matrix".to_owned()),
                },
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: Some(format!(
                    "mcp-matrix-final-{}",
                    request.turn_id.as_u64()
                )),
                finish: LlmFinish::Stop,
                usage: None,
                tool_calls: Vec::new(),
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        })
    }
}

async fn run_matrix_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
    fixture: LiveMcpFixture,
    ids: MatrixServerIds,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client.clone(), store)
        .with_task_queue(task_queue)
        .build();

    put_fixture_server(
        &api,
        &ids.small,
        &fixture.small_url,
        RemoteMcpExposure::Inject,
        Some(vec!["echo".to_owned(), "rich".to_owned()]),
        RemoteMcpApprovalPolicy::Never,
    )
    .await?;
    put_fixture_server(
        &api,
        &ids.large,
        &fixture.large_url,
        RemoteMcpExposure::Search,
        None,
        RemoteMcpApprovalPolicy::Always,
    )
    .await?;
    put_fixture_server(
        &api,
        &ids.selected,
        &fixture.large_url,
        RemoteMcpExposure::Search,
        Some(vec!["catalog_tool_039".to_owned()]),
        RemoteMcpApprovalPolicy::Never,
    )
    .await?;

    assert_eq!(discover_count(&api, &ids.small).await?, 2);
    assert_eq!(discover_count(&api, &ids.large).await?, LARGE_TOOL_COUNT);
    fixture.set_large_tool_count(LARGE_TOOL_COUNT + 1).await;
    // The public discovery boundary deliberately rate-limits one server id;
    // wait out that admission cooldown before proving the second read is live.
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    assert_eq!(
        discover_count(&api, &ids.large).await?,
        LARGE_TOOL_COUNT + 1,
        "discovery must read the server again instead of a stored inventory"
    );
    fixture.set_large_tool_count(LARGE_TOOL_COUNT).await;

    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        config: Some(
            SessionConfig {
                model: Some(model_to_api(&model)),
                features: Some(FeaturesConfig {
                    mcp: Some(api::McpFeature {
                        environment: None,
                        version: api::CURRENT_FEATURE_VERSION,
                        servers: vec![
                            McpServerAttachment {
                                server_id: ids.small.clone(),
                                tools: None,
                            },
                            McpServerAttachment {
                                server_id: ids.large.clone(),
                                tools: None,
                            },
                            McpServerAttachment {
                                server_id: ids.selected.clone(),
                                tools: None,
                            },
                        ],
                    }),
                    ..FeaturesConfig::default()
                }),
                ..SessionConfig::default()
            }
            .into(),
        ),
        profile: None,
        delete_after_close_ms: None,
        integration: None,
    })
    .await?;
    let started = api
        .start_run(RunStartParams {
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "Exercise the runtime MCP matrix".to_owned(),
                }],
            },
            submission_id: None,
            config: None,
            notify_on_terminal: None,
        })
        .await?;
    let pending = wait_for_pending_approval(&api, &session_id, &started.run.id).await?;
    match &pending.subject {
        api::InteractionSubjectView::McpToolCall {
            server_id,
            tool_name,
            ..
        } => {
            assert_eq!(server_id, &ids.large);
            assert_eq!(tool_name, "catalog_tool_039");
        }
        subject => anyhow::bail!("expected an MCP tool approval, got {subject:?}"),
    }
    api.respond_interactions(InteractionsRespondParams {
        session_id: session_id.as_str().to_owned(),
        responses: vec![InteractionResponseInput {
            interaction_id: pending.interaction_id,
            action: InteractionAction::Accept,
            values: Default::default(),
            note: Some("MCP matrix approval".to_owned()),
        }],
    })
    .await?;
    let terminal = wait_for_terminal_run(&api, &session_id, &started.run.id).await?;
    assert_eq!(
        final_assistant_text(&terminal),
        Some("runtime MCP matrix complete")
    );
    // The run view attaches the media the rich call handed the model to that
    // call, by handle, and the session's context carries the entries with
    // their handles for clients to resolve `media:` links against.
    let rich_call = terminal
        .tool_batches
        .iter()
        .flat_map(|batch| batch.calls.iter())
        .find(|call| call.call_id == "matrix_inject_rich")
        .expect("rich call in run view");
    let png_handle = harness::media::media_handle(&harness::BlobRef::from_bytes(RICH_PNG_BYTES));
    let pdf_handle = harness::media::media_handle(&harness::BlobRef::from_bytes(RICH_PDF_BYTES));
    assert_eq!(
        rich_call
            .media
            .iter()
            .map(|item| (item.handle.clone(), item.mime.clone(), item.name.clone()))
            .collect::<Vec<_>>(),
        vec![
            (png_handle.clone(), "image/png".to_owned(), None),
            (
                pdf_handle.clone(),
                "application/pdf".to_owned(),
                Some("brief.pdf".to_owned())
            ),
        ]
    );
    let session_view = read_session_view(&api, &session_id).await?;
    let handles = session_view
        .active_context
        .entries
        .iter()
        .filter_map(|entry| entry.content.media_handle.clone())
        .collect::<Vec<_>>();
    assert_eq!(handles, vec![png_handle, pdf_handle]);

    for server_id in [&ids.small, &ids.large, &ids.selected] {
        api.delete_mcp_server(McpServerDeleteParams {
            server_id: server_id.clone(),
        })
        .await?;
    }
    let handle = live_workflow_handle(&client, &session_id)?;
    let _ = handle
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("MCP live matrix cleanup")
                .build(),
        )
        .await;
    Ok(())
}

async fn put_fixture_server(
    api: &GatewayAgentApi,
    server_id: &str,
    server_url: &str,
    exposure: RemoteMcpExposure,
    allowed_tools: Option<Vec<String>>,
    approval: RemoteMcpApprovalPolicy,
) -> anyhow::Result<()> {
    api.put_mcp_server(McpServerPutParams {
        server: McpServerInput {
            server_id: server_id.to_owned(),
            display_name: Some(format!("MCP fixture {server_id}")),
            server_url: server_url.to_owned(),
            default_server_label: server_id.to_owned(),
            description: Some("Local Streamable HTTP MCP acceptance fixture".to_owned()),
            allowed_tools,
            execution: RemoteMcpExecution::Runtime,
            exposure,
            approval,
            defer_loading: None,
            allow_private_network: true,
            auth_policy: api::McpServerAuthPolicy::None,
            credential: None,
            headers: Default::default(),
            status: McpServerStatus::Active,
        },
        expected_revision: None,
    })
    .await?;
    Ok(())
}

async fn discover_count(api: &GatewayAgentApi, server_id: &str) -> anyhow::Result<usize> {
    let response = api
        .discover_mcp_server_tools(McpServerToolsDiscoverParams {
            server_id: server_id.to_owned(),
        })
        .await?;
    match response {
        McpServerToolsDiscoverResponse::Success { tools } => Ok(tools.len()),
        McpServerToolsDiscoverResponse::Failure { code, message, .. } => {
            anyhow::bail!("MCP discovery failed with {code:?}: {message}")
        }
    }
}

async fn wait_for_pending_approval(
    api: &GatewayAgentApi,
    session_id: &SessionId,
    run_id: &str,
) -> anyhow::Result<api::InteractionView> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let session = api
                .read_session(SessionReadParams {
                    session_id: session_id.as_str().to_owned(),
                    run_limit: None,
                })
                .await?
                .session;
            if let Some(run) = session.runs.iter().find(|run| run.id == run_id) {
                if let Some(approval) = run.pending_interactions.first() {
                    return Ok(approval.clone());
                }
                if matches!(
                    run.status,
                    api::RunStatus::Completed | api::RunStatus::Failed | api::RunStatus::Cancelled
                ) {
                    anyhow::bail!(
                        "MCP matrix run became terminal before approval: {:?}",
                        run.status
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for MCP approval"))?
}

fn assert_find_page(
    text: &str,
    expected_len: usize,
    next_cursor: Option<u64>,
    expected_name: &str,
) -> Result<(), CoreAgentIoError> {
    let value = find_page(text, expected_name)?;
    let tools = value["tools"]
        .as_array()
        .ok_or_else(|| CoreAgentIoError::Failed {
            message: format!("MCP find result has no tools array: {text}"),
        })?;
    if tools.len() != expected_len || value["nextCursor"].as_u64() != next_cursor {
        return Err(CoreAgentIoError::Failed {
            message: format!(
                "unexpected MCP find page: len={}, next={:?}, expected name={expected_name:?}, value={text}",
                tools.len(),
                value["nextCursor"].as_u64()
            ),
        });
    }
    Ok(())
}

fn find_page(text: &str, expected_name: &str) -> Result<Value, CoreAgentIoError> {
    if text.len() > 64 * 1024 {
        return Err(CoreAgentIoError::Failed {
            message: format!("MCP find result exceeded 64 KiB: {} bytes", text.len()),
        });
    }
    let value: Value = serde_json::from_str(text).map_err(io_error)?;
    let tools = value["tools"]
        .as_array()
        .ok_or_else(|| CoreAgentIoError::Failed {
            message: format!("MCP find result has no tools array: {text}"),
        })?;
    if !expected_name.is_empty()
        && !tools
            .iter()
            .any(|tool| tool["name"].as_str() == Some(expected_name))
    {
        return Err(CoreAgentIoError::Failed {
            message: format!("MCP find page did not contain {expected_name:?}: {text}"),
        });
    }
    Ok(value)
}

fn require_contains(text: &str, needle: &str, step: &str) -> Result<(), CoreAgentIoError> {
    if text.contains(needle) {
        Ok(())
    } else {
        Err(CoreAgentIoError::Failed {
            message: format!("MCP matrix step {step} expected {needle:?}, got {text}"),
        })
    }
}

fn io_error(error: impl std::fmt::Display) -> CoreAgentIoError {
    CoreAgentIoError::Failed {
        message: error.to_string(),
    }
}

#[derive(Clone)]
struct LiveMcpFixture {
    state: Arc<Mutex<FixtureState>>,
    server_task: Arc<FixtureTask>,
    small_url: String,
    large_url: String,
}

struct FixtureTask(tokio::task::JoinHandle<()>);

impl Drop for FixtureTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct FixtureState {
    large_tool_count: usize,
    calls: Vec<String>,
}

impl LiveMcpFixture {
    async fn start() -> anyhow::Result<Self> {
        let state = Arc::new(Mutex::new(FixtureState {
            large_tool_count: LARGE_TOOL_COUNT,
            calls: Vec::new(),
        }));
        let app = Router::new()
            .route("/{kind}", post(fixture_handler).delete(fixture_delete))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            state,
            server_task: Arc::new(FixtureTask(task)),
            small_url: format!("http://{address}/small"),
            large_url: format!("http://{address}/large"),
        })
    }

    async fn set_large_tool_count(&self, count: usize) {
        self.state.lock().await.large_tool_count = count;
    }

    async fn assert_calls(&self) -> anyhow::Result<()> {
        let calls = self.state.lock().await.calls.clone();
        let expected = BTreeSet::from([
            "small:echo".to_owned(),
            "small:rich".to_owned(),
            "large:catalog_tool_039".to_owned(),
        ]);
        let actual = calls.into_iter().collect::<BTreeSet<_>>();
        anyhow::ensure!(
            actual == expected,
            "unexpected MCP fixture calls: {actual:?}"
        );
        let _keep_alive = &self.server_task;
        Ok(())
    }
}

async fn fixture_handler(
    Path(kind): Path<String>,
    State(state): State<Arc<Mutex<FixtureState>>>,
    Json(request): Json<Value>,
) -> Response {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    match request.get("method").and_then(Value::as_str) {
        Some("server/discover") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "Method not found"}
        }))
        .into_response(),
        Some("initialize") => {
            let mut response = Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": format!("lightspeed-{kind}-fixture"), "version": "1"}
                }
            }))
            .into_response();
            response.headers_mut().insert(
                "mcp-session-id",
                HeaderValue::from_static("fixture-session"),
            );
            response
        }
        Some("notifications/initialized") => StatusCode::ACCEPTED.into_response(),
        Some("tools/list") => fixture_tools_list(&kind, state, id, &request).await,
        Some("tools/call") => fixture_tool_call(&kind, state, id, &request).await,
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

async fn fixture_tools_list(
    kind: &str,
    state: Arc<Mutex<FixtureState>>,
    id: Value,
    request: &Value,
) -> Response {
    if kind == "small" {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"tools": [
                {
                    "name": "echo",
                    "description": "Echo a value",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"value": {"type": "string"}},
                        "required": ["value"],
                        "additionalProperties": false
                    },
                    "annotations": {"readOnlyHint": true}
                },
                {
                    "name": "rich",
                    "description": "Return text, structured data, and an image",
                    "inputSchema": {"type": "object", "additionalProperties": false}
                }
            ]}
        }))
        .into_response();
    }
    if kind != "large" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let count = state.lock().await.large_tool_count;
    let offset = request
        .pointer("/params/cursor")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let end = (offset + LARGE_PAGE_SIZE).min(count);
    let tools = (offset..end)
        .map(|index| {
            let description = if index == 44 {
                "é".repeat(8_000)
            } else {
                format!("Catalog fixture operation {index:03} {}", "d".repeat(2_000))
            };
            json!({
                "name": format!("catalog_tool_{index:03}"),
                "description": description,
                "inputSchema": {
                    "type": "object",
                    "properties": {"value": {"type": "string"}},
                    "required": ["value"],
                    "additionalProperties": false
                }
            })
        })
        .collect::<Vec<_>>();
    let mut result = json!({"tools": tools});
    if end < count {
        result["nextCursor"] = Value::String(end.to_string());
    }
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

async fn fixture_tool_call(
    kind: &str,
    state: Arc<Mutex<FixtureState>>,
    id: Value,
    request: &Value,
) -> Response {
    let name = request
        .pointer("/params/name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let value = request
        .pointer("/params/arguments/value")
        .and_then(Value::as_str)
        .unwrap_or_default();
    state.lock().await.calls.push(format!("{kind}:{name}"));
    let result = match (kind, name) {
        ("small", "echo") => json!({
            "content": [{"type": "text", "text": format!("small-echo:{value}")}]
        }),
        ("small", "rich") => {
            use base64::Engine as _;
            let b64 = base64::engine::general_purpose::STANDARD;
            json!({
                "content": [
                    {"type": "text", "text": "rich-text"},
                    {"type": "image", "data": b64.encode(RICH_PNG_BYTES), "mimeType": "image/png"},
                    {"type": "audio", "data": b64.encode(b"RIFF"), "mimeType": "audio/wav"},
                    {"type": "resource", "resource": {
                        "uri": "fixture://docs/brief.pdf",
                        "mimeType": "application/pdf",
                        "blob": b64.encode(RICH_PDF_BYTES)
                    }}
                ],
                "structuredContent": {"kind": "rich", "count": 1}
            })
        }
        ("large", name) if name.starts_with("catalog_tool_") => json!({
            "content": [{
                "type": "text",
                "text": format!("large-call:{name}:{value}")
            }]
        }),
        _ => json!({
            "content": [{"type": "text", "text": "unknown fixture tool"}],
            "isError": true
        }),
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

async fn fixture_delete() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_mcp_approval_approve_and_reject_continue_runs() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let llm = Arc::new(ApprovalScriptedLlm {
        blobs: blobs.clone(),
    }) as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
    let activities = WorkerActivities::for_universe(
        support::live::live_universe_id()?,
        ActivityState::from_pg_store(store, llm, tools),
    );
    run_with_live_worker(activities, run_approval_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, npm install, and LIGHTSPEED_MCP_PRIVATE_NETWORKS allowing loopback"]
async fn temporal_live_runtime_mcp_search_call_and_approval() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let server_id = format!("runtime_configurator_{}", uuid::Uuid::new_v4().simple());
    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let llm = Arc::new(RuntimeMcpScriptedLlm {
        blobs: blobs.clone(),
        server_id: server_id.clone(),
        selected_tool: "lightspeed_models_list".to_owned(),
    }) as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
    let state = ActivityState::from_pg_store(store.clone(), llm, tools)
        .with_runtime_mcp_from_pg_store(store)?;
    let activities = WorkerActivities::for_universe(support::live::live_universe_id()?, state);
    run_with_live_worker(activities, move |client, task_queue, session_id| {
        run_runtime_mcp_live_client(client, task_queue, session_id, server_id)
    })
    .await
}

/// A model turn that mixes an `await` with two injected runtime MCP calls whose
/// server gates every call on approval. The two calls run in one parallel group,
/// so the batch must park once for both while the await stays pending, then
/// complete every call through its intended runtime after the decisions.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, npm install, and LIGHTSPEED_MCP_PRIVATE_NETWORKS allowing loopback"]
async fn temporal_live_runtime_mcp_mixed_await_batch_parks_once_and_completes() -> anyhow::Result<()>
{
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let server_id = format!("runtime_mixed_{}", uuid::Uuid::new_v4().simple());
    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let llm = Arc::new(MixedBatchScriptedLlm {
        blobs: blobs.clone(),
        server_id: server_id.clone(),
        selected_tool: "lightspeed_models_list".to_owned(),
    }) as Arc<dyn CoreAgentLlm>;
    // The hosted runtime is required: `sleep` and `await` are real tools here
    // and the mixed batch must take the production path through both activities.
    let hosted = Arc::new(SessionTools::from_pg_store(store.clone()));
    let tools: Arc<dyn CoreAgentTools> = hosted.clone();
    let state = ActivityState::from_pg_store(store.clone(), llm, tools)
        .with_hosted_tools(hosted)
        .with_runtime_mcp_from_pg_store(store)?;
    let activities = WorkerActivities::for_universe(support::live::live_universe_id()?, state);
    run_with_live_worker(activities, move |client, task_queue, session_id| {
        run_mixed_batch_live_client(client, task_queue, session_id, server_id)
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, npm install, and LIGHTSPEED_MCP_PRIVATE_NETWORKS allowing loopback"]
async fn temporal_live_mcp_and_session_links_materialize() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_mcp_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_unavailable_mcp_server_degrades_runs_and_refuses_only_new_attachments()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_unavailable_server_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra and LIGHTSPEED_MCP_PRIVATE_NETWORKS allowing loopback"]
async fn temporal_live_mcp_custom_headers_reach_the_server_and_follow_the_credential()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_custom_headers_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_model_key_replacement_is_validated_first_and_swaps_in_place()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_model_key_replacement_live_client).await
}

async fn run_model_key_replacement_live_client(
    client: Client,
    task_queue: String,
    _session_id: SessionId,
) -> anyhow::Result<()> {
    use credentials::{CredentialProviderStore as _, SecretStore as _};

    let store = pg_store_from_env().await?;
    let api = GatewayAgentApi::builder(client, store.clone())
        .with_task_queue(task_queue)
        .build();
    let provider_id = format!("model:replace_{}", uuid::Uuid::new_v4().simple());
    let row_id = credentials::CredentialProviderId::new(provider_id.clone());
    let stored_key = |store: Arc<store_pg::PgStore>, row_id: credentials::CredentialProviderId| async move {
        let record = store.read_credential_provider(&row_id).await?;
        let secret = record
            .credential_secret
            .clone()
            .ok_or_else(|| anyhow::anyhow!("model key provider has no credential"))?;
        let (_, value) = store.read_secret(&secret).await?;
        anyhow::Ok((secret, value.expose().to_owned()))
    };

    api.create_credential_provider(api::CredentialProviderCreateParams {
        vault: api.universe_id().to_string(),
        provider_id: Some(provider_id.clone()),
        display_name: Some("Replaceable key".to_owned()),
        config: api::CredentialProviderConfigInput::ModelApiKey { endpoint: None },
        secret: Some("key-one".to_owned()),
        bindable: None,
    })
    .await?;
    let (first_secret, first_value) = stored_key(store.clone(), row_id.clone()).await?;
    anyhow::ensure!(first_value == "key-one");

    let declare = |display_name: Option<&str>,
                   endpoint: Option<api::ModelEndpointConfig>,
                   secret: &str,
                   dry_run: bool| {
        api.put_credential_provider(api::CredentialProviderPutParams {
            vault: api.universe_id().to_string(),
            provider_id: provider_id.clone(),
            display_name: display_name.map(str::to_owned),
            config: api::CredentialProviderConfigInput::ModelApiKey { endpoint },
            secret: Some(secret.to_owned()),
            clear_secret: false,
            dry_run,
            bindable: None,
        })
    };

    // Declaring the provider as it is changes nothing, not even its secret.
    let same = declare(Some("Replaceable key"), None, "key-one", false).await?;
    anyhow::ensure!(!same.created && !same.secret_replaced);
    anyhow::ensure!(
        stored_key(store.clone(), row_id.clone()).await?
            == (first_secret.clone(), first_value.clone()),
        "an unchanged declaration must not rewrite the stored key"
    );

    // A declaration the engine rejects changes nothing: the old key stays.
    let rejected = declare(
        None,
        Some(api::ModelEndpointConfig {
            base_url: "https://models.example.com/v1".to_owned(),
            headers: Default::default(),
            api_kinds: Vec::new(),
        }),
        "key-two",
        false,
    )
    .await;
    anyhow::ensure!(rejected.is_err(), "an empty API-kind list must be refused");
    anyhow::ensure!(
        stored_key(store.clone(), row_id.clone()).await?
            == (first_secret.clone(), first_value.clone()),
        "a rejected declaration must keep the old key"
    );

    // A dry run reports the replacement and writes nothing.
    let preview = declare(Some("Replaced key"), None, "key-two", true).await?;
    anyhow::ensure!(!preview.created && preview.secret_replaced);
    anyhow::ensure!(preview.provider.display_name.as_deref() == Some("Replaced key"));
    anyhow::ensure!(
        stored_key(store.clone(), row_id.clone()).await? == (first_secret.clone(), first_value),
        "a dry run must keep the old key"
    );

    // A changed declaration swaps the key in place and deletes the old value.
    let replaced = declare(Some("Replaced key"), None, "key-two", false).await?;
    anyhow::ensure!(!replaced.created && replaced.secret_replaced);
    anyhow::ensure!(replaced.provider.provider_id == provider_id);
    let (second_secret, second_value) = stored_key(store.clone(), row_id.clone()).await?;
    anyhow::ensure!(second_value == "key-two" && second_secret != first_secret);
    anyhow::ensure!(
        store.read_secret(&first_secret).await.is_err(),
        "the replaced key is deleted"
    );

    // Settings alone change without touching the key.
    let renamed = declare(Some("Renamed"), None, "key-two", false).await?;
    anyhow::ensure!(!renamed.secret_replaced);
    anyhow::ensure!(renamed.provider.display_name.as_deref() == Some("Renamed"));
    anyhow::ensure!(
        stored_key(store.clone(), row_id.clone()).await? == (second_secret, second_value),
        "a settings change must keep the stored key"
    );

    // An endpoint header that names a credential. The declaration is refused,
    // in a dry run too, while the credential does not exist, and a plain value
    // under a name that carries a secret is refused whatever its value. Once
    // the credential is a token credential the declaration is accepted, and
    // what comes back names the credential under the lowercased header, never
    // its token.
    let header_suffix = uuid::Uuid::new_v4().simple().to_string();
    let header_credential = format!("cred_gateway_{header_suffix}");
    let header_token = format!("gateway-live-token-{header_suffix}");
    let credential_header = || api::RequestHeader::Credential {
        credential_id: header_credential.clone(),
        vault: None,
    };
    let declare_header = |header: api::RequestHeader, dry_run: bool| {
        declare(
            Some("Renamed"),
            Some(api::ModelEndpointConfig {
                base_url: "https://models.example.com/v1".to_owned(),
                headers: std::collections::BTreeMap::from([("X-Api-Key".to_owned(), header)]),
                api_kinds: vec!["openai:completions".to_owned()],
            }),
            "key-two",
            dry_run,
        )
    };
    for dry_run in [true, false] {
        let missing = declare_header(credential_header(), dry_run).await;
        anyhow::ensure!(
            missing.is_err_and(|error| error.kind == api::AgentApiErrorKind::NotFound),
            "a header must name a credential that exists"
        );
    }
    let plain = declare_header(
        api::RequestHeader::Literal {
            value: header_token.clone(),
        },
        false,
    )
    .await;
    anyhow::ensure!(
        plain.is_err_and(|error| error.kind == api::AgentApiErrorKind::InvalidRequest),
        "a header that carries a secret takes a credential, not a plain value"
    );
    api.create_credential(api::CredentialCreateParams {
        vault: api.universe_id().to_string(),
        credential_id: Some(header_credential.clone()),
        provider_id: None,
        exposure: api::CredentialExposure::Brokered,
        secret: header_token.clone(),
        display_name: Some("Model gateway".to_owned()),
        subject_hint: None,
        scopes: Vec::new(),
        audience: None,
        expires_at_ms: None,
        metadata: None,
        oauth: None,
    })
    .await?;
    let declared = declare_header(credential_header(), false).await?;
    anyhow::ensure!(!declared.created && !declared.secret_replaced);
    let api::CredentialProviderConfigView::ModelApiKey {
        endpoint: Some(endpoint),
    } = &declared.provider.config
    else {
        anyhow::bail!("the declared provider keeps its endpoint");
    };
    anyhow::ensure!(
        endpoint.headers
            == std::collections::BTreeMap::from([("x-api-key".to_owned(), credential_header())]),
        "the header is stored under its lowercased name and names the credential"
    );
    anyhow::ensure!(
        !serde_json::to_string(&declared.provider)?.contains(&header_token),
        "a provider never returns the token of a header credential"
    );
    let headers_in_document: bool = sqlx::query_scalar(
        "SELECT config_json #> '{endpoint,headers}' IS NOT NULL
         FROM credentials_providers WHERE vault_id = $1 AND provider_id = $2",
    )
    .bind(store.config().universe_id)
    .bind(provider_id.as_str())
    .fetch_one(store.pool())
    .await?;
    anyhow::ensure!(
        !headers_in_document,
        "headers are rows beside the provider, not part of its document"
    );
    // A credential that was revoked can no longer be declared for a header.
    api.revoke_credential(api::CredentialRevokeParams {
        vault: api.universe_id().to_string(),
        credential_id: header_credential.clone(),
    })
    .await?;
    let revoked = declare_header(credential_header(), true).await;
    anyhow::ensure!(
        revoked.is_err_and(|error| error.kind == api::AgentApiErrorKind::Rejected),
        "a header must name an active credential"
    );

    // A provider that does not exist is created by its declaration.
    let fresh_id = format!("model:declared_{}", uuid::Uuid::new_v4().simple());
    let preview = api
        .put_credential_provider(api::CredentialProviderPutParams {
            vault: api.universe_id().to_string(),
            provider_id: fresh_id.clone(),
            display_name: None,
            config: api::CredentialProviderConfigInput::ModelApiKey { endpoint: None },
            secret: Some("key-fresh".to_owned()),
            clear_secret: false,
            dry_run: true,
            bindable: None,
        })
        .await?;
    anyhow::ensure!(preview.created);
    anyhow::ensure!(
        store
            .read_credential_provider(&credentials::CredentialProviderId::new(fresh_id.clone()))
            .await
            .is_err(),
        "a dry run creates nothing"
    );
    let created = api
        .put_credential_provider(api::CredentialProviderPutParams {
            vault: api.universe_id().to_string(),
            provider_id: fresh_id.clone(),
            display_name: None,
            config: api::CredentialProviderConfigInput::ModelApiKey { endpoint: None },
            secret: Some("key-fresh".to_owned()),
            clear_secret: false,
            dry_run: false,
            bindable: None,
        })
        .await?;
    anyhow::ensure!(created.created && created.provider.has_secret);
    api.delete_credential_provider(api::CredentialProviderDeleteParams {
        vault: api.universe_id().to_string(),
        provider_id: fresh_id,
    })
    .await?;

    api.delete_credential_provider(api::CredentialProviderDeleteParams {
        vault: api.universe_id().to_string(),
        provider_id,
    })
    .await?;
    Ok(())
}

/// Records the custom headers of every request, then answers as the small
/// acceptance fixture.
#[derive(Clone)]
struct HeaderFixture {
    inner: Arc<Mutex<FixtureState>>,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

async fn header_fixture_handler(
    State(fixture): State<HeaderFixture>,
    headers: axum::http::HeaderMap,
    body: Json<Value>,
) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    fixture
        .seen
        .lock()
        .await
        .push((header("x-upstream-url"), header("x-upstream-token")));
    fixture_handler(Path("small".to_owned()), State(fixture.inner), body).await
}

async fn run_custom_headers_live_client(
    client: Client,
    task_queue: String,
    _session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let api = GatewayAgentApi::builder(client, store)
        .with_task_queue(task_queue)
        .build();
    let fixture = HeaderFixture {
        inner: Arc::new(Mutex::new(FixtureState {
            large_tool_count: 0,
            calls: Vec::new(),
        })),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/mcp", post(header_fixture_handler).delete(fixture_delete))
        .with_state(fixture.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let server_url = format!("http://{}/mcp", listener.local_addr()?);
    let _server = FixtureTask(tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    }));

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let credential_id = format!("cred_upstream_{suffix}");
    let token = format!("upstream-live-token-{suffix}");
    api.create_credential(api::CredentialCreateParams {
        vault: api.universe_id().to_string(),
        credential_id: Some(credential_id.clone()),
        provider_id: None,
        exposure: api::CredentialExposure::Brokered,
        secret: token.clone(),
        display_name: Some("Upstream tracker".to_owned()),
        subject_hint: None,
        scopes: Vec::new(),
        audience: None,
        expires_at_ms: None,
        metadata: None,
        oauth: None,
    })
    .await?;

    let server_id = format!("gateway_{suffix}");
    let headers = std::collections::BTreeMap::from([
        (
            "X-Upstream-Url".to_owned(),
            api::RequestHeader::Literal {
                value: "https://tracker.example.com".to_owned(),
            },
        ),
        (
            "X-Upstream-Token".to_owned(),
            api::RequestHeader::Credential {
                credential_id: credential_id.clone(),
                vault: None,
            },
        ),
    ]);
    let server = |headers| McpServerPutParams {
        server: McpServerInput {
            server_id: server_id.clone(),
            display_name: Some("Header gateway".to_owned()),
            server_url: server_url.clone(),
            default_server_label: "gateway".to_owned(),
            description: None,
            allowed_tools: None,
            execution: RemoteMcpExecution::Runtime,
            exposure: RemoteMcpExposure::Inject,
            approval: RemoteMcpApprovalPolicy::Never,
            defer_loading: None,
            allow_private_network: true,
            auth_policy: api::McpServerAuthPolicy::None,
            credential: None,
            headers,
            status: McpServerStatus::Active,
        },
        expected_revision: None,
    };
    // A name that carries a secret takes a credential: a plain value would be
    // returned to every reader of the server.
    let plain = api
        .put_mcp_server(server(std::collections::BTreeMap::from([(
            "X-Api-Key".to_owned(),
            api::RequestHeader::Literal {
                value: token.clone(),
            },
        )])))
        .await;
    anyhow::ensure!(
        plain.is_err_and(|error| error.kind == api::AgentApiErrorKind::InvalidRequest),
        "a header that carries a secret takes a credential, not a plain value"
    );
    let created = api.put_mcp_server(server(headers)).await?.server;
    // Names come back lowercased; the credential is named, never its token.
    anyhow::ensure!(
        created.headers.keys().collect::<Vec<_>>() == vec!["x-upstream-token", "x-upstream-url"],
        "unexpected stored header names: {:?}",
        created.headers.keys()
    );
    let view = serde_json::to_string(&created)?;
    anyhow::ensure!(
        !view.contains(&token),
        "a server view must never carry the token"
    );

    let tools = discover_count(&api, &server_id).await?;
    anyhow::ensure!(tools > 0, "the fixture advertises tools");
    let seen = fixture.seen.lock().await.clone();
    anyhow::ensure!(!seen.is_empty(), "discovery reached the fixture");
    anyhow::ensure!(
        seen.iter()
            .all(|(url, sent)| url == "https://tracker.example.com" && sent == &token),
        "every request carries both headers: {seen:?}"
    );

    // Replacing the credential's value reaches the server on the next request
    // without editing the server.
    let rotated = format!("upstream-live-token-rotated-{suffix}");
    let declare = |token: &str, display_name: &str, dry_run: bool| {
        api.put_credential(api::CredentialPutParams {
            vault: api.universe_id().to_string(),
            credential_id: credential_id.clone(),
            provider_id: None,
            exposure: api::CredentialExposure::Brokered,
            secret: Some(token.to_owned()),
            display_name: Some(display_name.to_owned()),
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            expires_at_ms: None,
            metadata: None,
            dry_run,
        })
    };
    // Declaring the credential as it is changes nothing.
    let same = declare(&token, "Upstream tracker", false).await?;
    anyhow::ensure!(!same.created && !same.secret_replaced);
    anyhow::ensure!(same.credential.updated_at_ms == same.credential.created_at_ms);
    // A dry run reports the replacement without making it.
    let preview = declare(&rotated, "Upstream tracker", true).await?;
    anyhow::ensure!(!preview.created && preview.secret_replaced);
    // Its settings follow the declaration without touching the token.
    let renamed = declare(&token, "Tracker", false).await?;
    anyhow::ensure!(!renamed.secret_replaced);
    anyhow::ensure!(renamed.credential.display_name.as_deref() == Some("Tracker"));
    // What a credential is never changes.
    let exposed = api
        .put_credential(api::CredentialPutParams {
            vault: api.universe_id().to_string(),
            credential_id: credential_id.clone(),
            provider_id: None,
            exposure: api::CredentialExposure::Retrievable,
            secret: Some(token.clone()),
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            expires_at_ms: None,
            metadata: None,
            dry_run: false,
        })
        .await;
    anyhow::ensure!(
        exposed.is_err_and(|error| error.kind == api::AgentApiErrorKind::Conflict),
        "exposure is fixed when the credential is made"
    );
    let replaced = declare(&rotated, "Tracker", false).await?;
    anyhow::ensure!(!replaced.created && replaced.secret_replaced);
    anyhow::ensure!(
        replaced.credential.credential_id == credential_id,
        "replacement keeps the credential id"
    );
    let before_rotation = fixture.seen.lock().await.len();
    // Discovery of one server is rate-limited to one attempt every two seconds.
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    discover_count(&api, &server_id).await?;
    let after = fixture.seen.lock().await[before_rotation..].to_vec();
    anyhow::ensure!(
        !after.is_empty(),
        "discovery after replacement reached the fixture"
    );
    anyhow::ensure!(
        after.iter().all(|(_, sent)| sent == &rotated),
        "every request after the replacement carries the new token: {after:?}"
    );

    // A revoked credential is never sent: discovery fails before any request.
    api.revoke_credential(api::CredentialRevokeParams {
        vault: api.universe_id().to_string(),
        credential_id: credential_id.clone(),
    })
    .await?;
    let requests_before = fixture.seen.lock().await.len();
    // Discovery of one server is rate-limited to one attempt every two seconds.
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    let revoked = api
        .discover_mcp_server_tools(McpServerToolsDiscoverParams {
            server_id: server_id.clone(),
        })
        .await?;
    anyhow::ensure!(
        matches!(revoked, McpServerToolsDiscoverResponse::Failure { .. }),
        "discovery with a revoked header credential must fail: {revoked:?}"
    );
    anyhow::ensure!(
        fixture.seen.lock().await.len() == requests_before,
        "nothing is sent once the credential is revoked"
    );

    api.delete_mcp_server(McpServerDeleteParams { server_id })
        .await?;
    Ok(())
}

/// A runtime MCP server whose bearer token and credential header live in a
/// shared vault attached to the universe. The server names no vault: the
/// write finds both credentials through the universe's list and records the
/// vault, and every later use resolves them through that vault alone, both
/// for discovery in the gateway and for a session's tool call in the worker.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra and LIGHTSPEED_MCP_PRIVATE_NETWORKS allowing loopback"]
async fn temporal_live_runtime_mcp_tokens_resolve_through_an_attached_shared_vault()
-> anyhow::Result<()> {
    use temporal_runtime::{
        DeploymentStores,
        gateway::request_context::{RequestContext, with_request_context},
    };
    use temporal_workflow::{TemporalConnectionConfig, connect_temporal};

    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let deployment = support::live::live_deployment_api(&client).await?;
    let universe_id = uuid::Uuid::new_v4();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let scenario = SharedVaultMcpScenario {
        universe_id,
        vault: format!("live-mcp-vault-{}", &suffix[..12]),
        server_id: format!("shared_vault_{suffix}"),
        bearer_credential: format!("cred_bearer_{suffix}"),
        bearer_token: format!("shared-vault-bearer-{suffix}"),
        header_credential: format!("cred_header_{suffix}"),
        header_token: format!("shared-vault-header-{suffix}"),
        fixture: VaultTokenFixture::start().await?,
        store: DeploymentStores::from_env().await?.store_for(universe_id),
    };

    let blobs: Arc<dyn BlobStore> = scenario.store.clone();
    let llm = Arc::new(SharedVaultScriptedLlm {
        script: MatrixScriptedLlm {
            blobs: blobs.clone(),
            ids: MatrixServerIds {
                small: scenario.server_id.clone(),
                large: String::new(),
                selected: String::new(),
            },
        },
        server_id: scenario.server_id.clone(),
    }) as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
    let state = ActivityState::from_pg_store(scenario.store.clone(), llm, tools)
        .with_runtime_mcp_from_pg_store(scenario.store.clone())?;
    let activities = WorkerActivities::for_universe(universe_id, state);

    let as_universe = || RequestContext::local(api::AccessScope::Universe { universe_id });
    // Setup fails inside this future, so the cleanup below runs for it too.
    let result = with_request_context(as_universe(), async {
        let vault_id = with_request_context(
            RequestContext::local(api::AccessScope::Deployment),
            scenario.set_up(&deployment),
        )
        .await?;
        run_with_live_worker(activities, |client, task_queue, session_id| {
            scenario.run(client, task_queue, session_id, vault_id)
        })
        .await
    })
    .await;

    // The server names the vault, which keeps it attached until it is gone.
    let server_removed = with_request_context(as_universe(), async {
        let api = GatewayAgentApi::builder(client.clone(), scenario.store.clone()).build();
        match api
            .delete_mcp_server(McpServerDeleteParams {
                server_id: scenario.server_id.clone(),
            })
            .await
        {
            Err(error) if error.kind != api::AgentApiErrorKind::NotFound => Err(error.into()),
            _ => anyhow::Ok(()),
        }
    })
    .await;
    let cleanup =
        support::live::remove_test_vault_and_universe(&deployment, universe_id, &scenario.vault)
            .await;
    result.and(server_removed).and(cleanup)
}

struct SharedVaultMcpScenario {
    universe_id: uuid::Uuid,
    vault: String,
    server_id: String,
    bearer_credential: String,
    bearer_token: String,
    header_credential: String,
    header_token: String,
    fixture: VaultTokenFixture,
    store: Arc<store_pg::PgStore>,
}

impl SharedVaultMcpScenario {
    /// Create the shared vault with both credentials in it, then the
    /// universe with the vault attached. Returns the vault's id.
    async fn set_up(
        &self,
        deployment: &temporal_runtime::gateway::GatewayDeploymentApi,
    ) -> anyhow::Result<String> {
        use api::{DeploymentApiService as _, VaultApiService as _};

        let vault = deployment
            .create_vault(api::DeploymentVaultCreateParams {
                vault_id: None,
                handle: self.vault.clone(),
                display_name: Some("Live MCP vault".to_owned()),
                metadata: Default::default(),
            })
            .await?
            .vault;
        for (credential_id, token) in [
            (&self.bearer_credential, &self.bearer_token),
            (&self.header_credential, &self.header_token),
        ] {
            deployment
                .shared_vault_api(&self.vault)
                .await?
                .put_credential(api::CredentialPutParams {
                    vault: self.vault.clone(),
                    credential_id: credential_id.clone(),
                    provider_id: None,
                    exposure: api::CredentialExposure::Brokered,
                    secret: Some(token.clone()),
                    display_name: Some("Shared MCP token".to_owned()),
                    subject_hint: None,
                    scopes: Vec::new(),
                    audience: Some(self.fixture.url.clone()),
                    expires_at_ms: None,
                    metadata: None,
                    dry_run: false,
                })
                .await?;
        }
        deployment
            .create_universe(api::DeploymentUniverseCreateParams {
                universe_id: self.universe_id.to_string(),
                handle: None,
                metadata: Default::default(),
                protected: false,
                expires_at_ms: None,
                vaults: vec![self.vault.clone()],
            })
            .await?;
        Ok(vault.vault_id)
    }

    async fn run(
        &self,
        client: Client,
        task_queue: String,
        session_id: SessionId,
        vault_id: String,
    ) -> anyhow::Result<()> {
        let model = support::live::openai_live_model();
        support::live::seed_agent_default(&self.store, &model).await?;
        let api = GatewayAgentApi::builder(client.clone(), self.store.clone())
            .with_task_queue(task_queue)
            .build();

        let created = api
            .put_mcp_server(McpServerPutParams {
                server: McpServerInput {
                    server_id: self.server_id.clone(),
                    display_name: Some("Shared vault server".to_owned()),
                    server_url: self.fixture.url.clone(),
                    default_server_label: "shared".to_owned(),
                    description: None,
                    allowed_tools: None,
                    execution: RemoteMcpExecution::Runtime,
                    exposure: RemoteMcpExposure::Inject,
                    approval: RemoteMcpApprovalPolicy::Never,
                    defer_loading: None,
                    allow_private_network: true,
                    auth_policy: api::McpServerAuthPolicy::RequiredBearer,
                    credential: Some(api::McpServerCredential::Credential {
                        credential_id: self.bearer_credential.clone(),
                        vault: None,
                    }),
                    headers: std::collections::BTreeMap::from([(
                        "X-Upstream-Token".to_owned(),
                        api::RequestHeader::Credential {
                            credential_id: self.header_credential.clone(),
                            vault: None,
                        },
                    )]),
                    status: McpServerStatus::Active,
                },
                expected_revision: None,
            })
            .await?
            .server;
        // Neither credential is in the universe's own vault: the write found
        // both in the attached vault and records it.
        anyhow::ensure!(
            created.credential
                == Some(api::McpServerCredential::Credential {
                    credential_id: self.bearer_credential.clone(),
                    vault: Some(vault_id.clone()),
                }),
            "the bearer credential is recorded with the shared vault: {:?}",
            created.credential
        );
        anyhow::ensure!(
            created.headers.get("x-upstream-token")
                == Some(&api::RequestHeader::Credential {
                    credential_id: self.header_credential.clone(),
                    vault: Some(vault_id.clone()),
                }),
            "the header credential is recorded with the shared vault: {:?}",
            created.headers
        );

        // Discovery in the gateway sends both tokens from the shared vault.
        anyhow::ensure!(discover_count(&api, &self.server_id).await? > 0);
        self.fixture
            .require_tokens("tools/list", &self.bearer_token, &self.header_token)
            .await?;

        api.start_session(SessionStartParams {
            engine: None,
            access: None,
            metadata: Default::default(),
            session_id: Some(session_id.as_str().to_owned()),
            display_name: None,
            config: Some(
                SessionConfig {
                    model: Some(model_to_api(&model)),
                    features: Some(FeaturesConfig {
                        mcp: Some(api::McpFeature {
                            environment: None,
                            version: api::CURRENT_FEATURE_VERSION,
                            servers: vec![McpServerAttachment {
                                server_id: self.server_id.clone(),
                                tools: None,
                            }],
                        }),
                        ..FeaturesConfig::default()
                    }),
                    ..SessionConfig::default()
                }
                .into(),
            ),
            profile: None,
            delete_after_close_ms: None,
            integration: None,
        })
        .await?;
        let started = api
            .start_run(RunStartParams {
                session_id: session_id.as_str().to_owned(),
                source: RunStartSource::Input {
                    items: vec![InputItem::Text {
                        provenance_ref: None,
                        origin: None,
                        text: "Echo through the shared vault server".to_owned(),
                    }],
                },
                submission_id: None,
                config: None,
                notify_on_terminal: None,
            })
            .await?;
        let terminal = wait_for_terminal_run(&api, &session_id, &started.run.id).await;
        let _ = client
            .get_workflow_handle::<temporal_workflow::AgentSessionWorkflow>(
                temporal_workflow::compose_workflow_id(self.universe_id, &session_id),
            )
            .terminate(
                WorkflowTerminateOptions::builder()
                    .reason("shared vault MCP live test cleanup")
                    .build(),
            )
            .await;
        let terminal = terminal?;
        anyhow::ensure!(
            terminal.status == api::RunStatus::Completed,
            "the run completes: {terminal:?}"
        );
        let output = final_assistant_text(&terminal).unwrap_or_default();
        anyhow::ensure!(
            output.contains("small-echo:shared"),
            "the tool call reached the server: {output}"
        );
        // The worker's tool call sends both tokens from the shared vault.
        self.fixture
            .require_tokens("tools/call", &self.bearer_token, &self.header_token)
            .await
    }
}

#[derive(Clone)]
struct VaultTokenFixture {
    /// Each request's JSON-RPC method, `Authorization` and `X-Upstream-Token`.
    seen: Arc<Mutex<Vec<(String, String, String)>>>,
    url: String,
    _server: Arc<FixtureTask>,
}

impl VaultTokenFixture {
    async fn start() -> anyhow::Result<Self> {
        let inner = Arc::new(Mutex::new(FixtureState::default()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let state = (inner, seen.clone());
        let app = Router::new()
            .route(
                "/mcp",
                post(vault_token_fixture_handler).delete(fixture_delete),
            )
            .with_state(state);
        let server = FixtureTask(tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        }));
        Ok(Self {
            seen,
            url,
            _server: Arc::new(server),
        })
    }

    /// Requests of a method reached the server, each with both tokens.
    async fn require_tokens(&self, method: &str, bearer: &str, header: &str) -> anyhow::Result<()> {
        let seen = self.seen.lock().await.clone();
        let requests: Vec<_> = seen.iter().filter(|(seen, _, _)| seen == method).collect();
        anyhow::ensure!(
            !requests.is_empty(),
            "no {method} request reached the server"
        );
        let bearer = format!("Bearer {bearer}");
        anyhow::ensure!(
            requests
                .iter()
                .all(|(_, authorization, token)| authorization == &bearer && token == header),
            "every {method} request carries both tokens from the shared vault: {requests:?}"
        );
        Ok(())
    }
}

type VaultTokenFixtureState = (
    Arc<Mutex<FixtureState>>,
    Arc<Mutex<Vec<(String, String, String)>>>,
);

async fn vault_token_fixture_handler(
    State((inner, seen)): State<VaultTokenFixtureState>,
    headers: axum::http::HeaderMap,
    body: Json<Value>,
) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    seen.lock()
        .await
        .push((method, header("authorization"), header("x-upstream-token")));
    fixture_handler(Path("small".to_owned()), State(inner), body).await
}

/// Calls the shared vault server's `echo` tool once, then answers with its
/// result.
struct SharedVaultScriptedLlm {
    script: MatrixScriptedLlm,
    server_id: String,
}

#[async_trait]
impl CoreAgentLlm for SharedVaultScriptedLlm {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let latest = request
            .request
            .context
            .entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.kind {
                ContextEntryKind::ToolResult { .. } => Some(entry.content.content_ref.clone()),
                _ => None,
            });
        let Some(result_ref) = latest else {
            let binding =
                scripted_injected_tool(&request, &self.server_id, "echo").ok_or_else(|| {
                    CoreAgentIoError::Failed {
                        message: format!("server {} offers no injected echo tool", self.server_id),
                    }
                })?;
            return self
                .script
                .tool_call(
                    &request,
                    binding.tool_name.as_str(),
                    "shared_vault_echo",
                    json!({"value": "shared"}),
                )
                .await;
        };
        let result = self
            .script
            .blobs
            .read_text(&result_ref)
            .await
            .map_err(io_error)?;
        require_contains(&result, "small-echo:shared", "shared_vault_echo")?;
        self.script
            .final_result(&request, &format!("shared vault MCP completed: {result}"))
            .await
    }
}

async fn run_unavailable_server_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client, store)
        .with_task_queue(task_queue)
        .build();

    let unique = uuid::Uuid::new_v4().simple().to_string();
    let label = format!("degrade{}", &unique[..8]);
    let tool_id = format!("mcp_{label}");
    let put_server =
        |server_id: String, label: String, status: McpServerStatus, revision: Option<u64>| {
            McpServerPutParams {
                server: McpServerInput {
                    server_id,
                    display_name: None,
                    server_url: "https://mcp.example.test/mcp".to_owned(),
                    default_server_label: label,
                    description: None,
                    allowed_tools: None,
                    execution: api::RemoteMcpExecution::Provider,
                    exposure: api::RemoteMcpExposure::Inject,
                    approval: RemoteMcpApprovalPolicy::Never,
                    defer_loading: None,
                    allow_private_network: false,
                    auth_policy: api::McpServerAuthPolicy::None,
                    credential: None,
                    headers: Default::default(),
                    status,
                },
                expected_revision: revision,
            }
        };
    let attaching = |servers: &[&str]| SessionConfig {
        model: Some(model_to_api(&model)),
        features: Some(FeaturesConfig {
            mcp: Some(api::McpFeature {
                environment: None,
                version: api::CURRENT_FEATURE_VERSION,
                servers: servers
                    .iter()
                    .map(|server_id| McpServerAttachment {
                        server_id: (*server_id).to_owned(),
                        tools: None,
                    })
                    .collect(),
            }),
            ..Default::default()
        }),
        ..SessionConfig::default()
    };
    let start_params =
        |session_id: Option<String>, config: Option<SessionConfig>| SessionStartParams {
            engine: None,
            access: None,
            metadata: Default::default(),
            session_id,
            display_name: None,
            config: config.map(Into::into),
            profile: None,
            delete_after_close_ms: None,
            integration: None,
        };

    let server_id = format!("degrade_{unique}");
    api.put_mcp_server(put_server(
        server_id.clone(),
        label.clone(),
        McpServerStatus::Active,
        None,
    ))
    .await?;
    let disabled_id = format!("disabled_{unique}");
    api.put_mcp_server(put_server(
        disabled_id.clone(),
        format!("off{}", &unique[..8]),
        McpServerStatus::Disabled,
        None,
    ))
    .await?;

    // A caller naming a server it cannot use hears so, before anything exists.
    let refused = api
        .start_session(start_params(None, Some(attaching(&[&disabled_id]))))
        .await
        .expect_err("start names a disabled server");
    assert_eq!(refused.kind, api::AgentApiErrorKind::Rejected);
    assert!(refused.message.contains("disabled"), "{refused:?}");

    api.start_session(start_params(
        Some(session_id.as_str().to_owned()),
        Some(attaching(&[&server_id])),
    ))
    .await?;
    let has_tool = |view: &api::SessionView| {
        view.active_tools
            .tools
            .iter()
            .any(|tool| tool.tool_id == tool_id)
    };
    let notice = |view: &api::SessionView| {
        view.active_context
            .entries
            .iter()
            .rfind(|entry| entry.key.as_deref() == Some(temporal_workflow::MCP_CATALOG_CONTEXT_KEY))
            .map(|entry| entry.text.clone().unwrap_or_default())
    };
    let view = read_session_view(&api, &session_id).await?;
    assert!(has_tool(&view));
    assert_eq!(notice(&view), None);

    // Disabling it stops nothing: the run proceeds without the tool, told why.
    api.put_mcp_server(put_server(
        server_id.clone(),
        label.clone(),
        McpServerStatus::Disabled,
        Some(1),
    ))
    .await?;
    let run_to_completion = async |text: &str| -> anyhow::Result<api::RunView> {
        let run = support::live::start_text_run(&api, &session_id, text).await?;
        wait_for_terminal_run(&api, &session_id, run.id.as_str()).await
    };
    assert_eq!(
        run_to_completion("first").await?.status,
        api::RunStatus::Completed
    );
    let view = read_session_view(&api, &session_id).await?;
    assert!(!has_tool(&view));
    let text = notice(&view).expect("the model is told");
    assert!(
        text.contains(&format!("{server_id}: MCP server is disabled")),
        "{text}"
    );

    // A save keeping the attachment still goes through; only a new one is refused.
    let mut edited = attaching(&[&server_id]);
    edited.limits = Some(api::LimitsConfig {
        max_turns: Some(50),
    });
    api.put_session_config(SessionConfigPutParams {
        session_id: session_id.as_str().to_owned(),
        expected_config_revision: None,
        config: edited.into(),
    })
    .await?;
    let refused = api
        .put_session_config(SessionConfigPutParams {
            session_id: session_id.as_str().to_owned(),
            expected_config_revision: None,
            config: attaching(&[&server_id, &disabled_id]).into(),
        })
        .await
        .expect_err("the put newly names a disabled server");
    assert_eq!(refused.kind, api::AgentApiErrorKind::Rejected);

    // Deleting behaves the same, and a profile bringing the server in is not refused.
    api.delete_mcp_server(McpServerDeleteParams {
        server_id: server_id.clone(),
    })
    .await?;
    assert_eq!(
        run_to_completion("second").await?.status,
        api::RunStatus::Completed
    );
    let text = notice(&read_session_view(&api, &session_id).await?).expect("the model is told");
    assert!(text.contains("not found"), "{text}");
    api.apply_profile(api::ProfileApplyParams {
        session_id: session_id.as_str().to_owned(),
        profile: api::ProfileSource::Inline {
            profile: Box::new(api::InlineAgentProfile {
                display_name: None,
                description: None,
                document: api::ProfileDocument {
                    config: Some(attaching(&[&server_id, &disabled_id])),
                    instructions: None,
                    metadata: Default::default(),
                    retention: None,
                },
            }),
        },
        expected_config_revision: None,
        expected_tools_revision: None,
    })
    .await?;
    let from_profile = SessionId::new(format!("degrade_profile_{unique}"));
    api.start_session(SessionStartParams {
        profile: Some(api::ProfileSource::Inline {
            profile: Box::new(api::InlineAgentProfile {
                display_name: None,
                description: None,
                document: api::ProfileDocument {
                    config: Some(attaching(&[&server_id])),
                    instructions: None,
                    metadata: Default::default(),
                    retention: None,
                },
            }),
        }),
        ..start_params(Some(from_profile.as_str().to_owned()), None)
    })
    .await?;
    assert!(notice(&read_session_view(&api, &from_profile).await?).is_some());

    // Bringing the server back restores the tool and takes the notice away.
    api.put_mcp_server(put_server(
        server_id.clone(),
        label.clone(),
        McpServerStatus::Active,
        None,
    ))
    .await?;
    api.put_session_config(SessionConfigPutParams {
        session_id: session_id.as_str().to_owned(),
        expected_config_revision: None,
        config: {
            let mut chosen = attaching(&[&server_id]);
            chosen.generation = Some(api::GenerationConfig {
                tool_choice: Some(api::ToolChoice::Specific {
                    tool_id: tool_id.clone(),
                }),
                ..Default::default()
            });
            chosen
        }
        .into(),
    })
    .await?;
    let view = read_session_view(&api, &session_id).await?;
    assert!(has_tool(&view));
    assert_eq!(notice(&view), None);

    // A session's own choice left dangling fails its runs with the real message,
    // and the session stays usable.
    api.put_mcp_server(put_server(
        server_id.clone(),
        label,
        McpServerStatus::Disabled,
        Some(1),
    ))
    .await?;
    let failed = run_to_completion("third").await?;
    assert_eq!(failed.status, api::RunStatus::Failed);
    let message = failed.failure.expect("a failure").message;
    assert!(
        message.contains(&format!(
            "tool_choice references missing active tool {tool_id}"
        )),
        "{message}"
    );
    api.put_session_config(SessionConfigPutParams {
        session_id: session_id.as_str().to_owned(),
        expected_config_revision: None,
        config: attaching(&[&server_id]).into(),
    })
    .await?;
    assert_eq!(
        run_to_completion("fourth").await?.status,
        api::RunStatus::Completed
    );

    for session in [&session_id, &from_profile] {
        api.close_session(api::SessionCloseParams {
            session_id: session.as_str().to_owned(),
            force: true,
        })
        .await?;
    }
    api.delete_mcp_server(McpServerDeleteParams { server_id })
        .await?;
    api.delete_mcp_server(McpServerDeleteParams {
        server_id: disabled_id,
    })
    .await?;
    Ok(())
}

#[derive(Clone)]
struct ApprovalScriptedLlm {
    blobs: Arc<dyn BlobStore>,
}

#[derive(Clone)]
struct RuntimeMcpScriptedLlm {
    blobs: Arc<dyn BlobStore>,
    server_id: String,
    selected_tool: String,
}

#[async_trait]
impl CoreAgentLlm for RuntimeMcpScriptedLlm {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let latest_result = request
            .request
            .context
            .entries
            .iter()
            .rev()
            .find_map(|entry| {
                let ContextEntryKind::ToolResult { call_id, .. } = &entry.kind else {
                    return None;
                };
                Some((call_id.clone(), entry.content.content_ref.clone()))
            });
        match latest_result {
            None => {
                self.tool_call(
                    &request,
                    "mcp_find_tools",
                    "runtime_find",
                    serde_json::json!({"server": self.server_id, "query": "models"}),
                )
                .await
            }
            Some((call_id, result_ref)) if call_id.as_str() == "runtime_find" => {
                let result = self.blobs.read_text(&result_ref).await.map_err(io_error)?;
                if !result.contains(&self.selected_tool) {
                    return Err(CoreAgentIoError::Failed {
                        message: format!(
                            "runtime MCP search did not return {}: {result}",
                            self.selected_tool
                        ),
                    });
                }
                self.tool_call(
                    &request,
                    "mcp_call",
                    "runtime_call",
                    serde_json::json!({
                        "server": self.server_id,
                        "tool": self.selected_tool,
                        "arguments": {}
                    }),
                )
                .await
            }
            Some((_call_id, result_ref)) => {
                let result = self.blobs.read_text(&result_ref).await.map_err(io_error)?;
                self.final_result(&request, format!("runtime MCP completed: {result}"))
                    .await
            }
        }
    }
}

impl RuntimeMcpScriptedLlm {
    async fn tool_call(
        &self,
        request: &LlmGenerationRequest,
        tool: &str,
        call_id: &str,
        arguments: serde_json::Value,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        if test_support::scripted_tool_id(request, tool).is_none() {
            return Err(CoreAgentIoError::Failed {
                message: format!("runtime MCP scripted model expected {tool}"),
            });
        }
        let arguments_ref = self
            .blobs
            .put_bytes(serde_json::to_vec(&arguments).map_err(io_error)?)
            .await
            .map_err(io_error)?;
        let call_id = ToolCallId::new(call_id);
        let tool_name = ToolName::new(tool);
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: vec![ContextEntryInput {
                kind: ContextEntryKind::ToolCall {
                    call_id: call_id.clone(),
                    name: tool_name.clone(),
                },
                content: harness::ContentRef {
                    content_ref: arguments_ref.clone(),
                    media_type: Some("application/json".to_owned()),
                    provider_kind: Some("runtime-mcp-script".to_owned()),
                },
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: Some(format!("runtime-mcp-{}", request.turn_id.as_u64())),
                finish: LlmFinish::ToolCalls,
                usage: None,
                tool_calls: vec![ObservedToolCall {
                    call_id,
                    target: test_support::scripted_tool_id(request, tool_name.as_str())
                        .map(Into::into),
                    tool_name,
                    provider_kind: Some("runtime-mcp-script".to_owned()),
                    arguments_ref,
                    native_call_ref: None,
                }],
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        })
    }

    async fn final_result(
        &self,
        request: &LlmGenerationRequest,
        text: String,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let content_ref = self
            .blobs
            .put_bytes(text.into_bytes())
            .await
            .map_err(io_error)?;
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: vec![ContextEntryInput {
                kind: ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant,
                },
                content: harness::ContentRef {
                    content_ref,
                    media_type: Some("text/plain".to_owned()),
                    provider_kind: Some("runtime-mcp-script".to_owned()),
                },
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: Some(format!(
                    "runtime-mcp-final-{}",
                    request.turn_id.as_u64()
                )),
                finish: LlmFinish::Stop,
                usage: None,
                tool_calls: Vec::new(),
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        })
    }
}

#[async_trait]
impl CoreAgentLlm for ApprovalScriptedLlm {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let decision = request
            .request
            .context
            .entries
            .iter()
            .rev()
            .find_map(|entry| {
                let ContextEntryKind::McpApprovalResponse { approve, .. } = entry.kind else {
                    return None;
                };
                match &entry.source {
                    harness::ContextEntrySource::InteractionResponse { run_id, .. }
                        if *run_id == request.run_id =>
                    {
                        Some(approve)
                    }
                    _ => None,
                }
            });
        if let Some(approve) = decision {
            let output_ref = self
                .blobs
                .put_bytes(
                    format!("approval continuation observed: approve={approve}").into_bytes(),
                )
                .await
                .map_err(io_error)?;
            return Ok(LlmGenerationResult {
                run_id: request.run_id,
                turn_id: request.turn_id,
                status: LlmGenerationStatus::Succeeded,
                failure_ref: None,
                rejected_entry_ids: Vec::new(),
                context_entries: vec![ContextEntryInput {
                    kind: ContextEntryKind::Message {
                        role: ContextMessageRole::Assistant,
                    },
                    content: harness::ContentRef {
                        content_ref: output_ref,
                        media_type: Some("text/plain".to_owned()),
                        provider_kind: Some("approval-script".to_owned()),
                    },
                    preview: None,
                    origin: None,
                    provenance_ref: None,
                    token_estimate: None,
                }],
                facts: LlmGenerationFacts {
                    duration_ms: None,
                    provider_response_id: Some(format!(
                        "approval-final-{}-{}",
                        request.run_id.as_u64(),
                        request.turn_id.as_u64()
                    )),
                    finish: LlmFinish::Stop,
                    usage: None,
                    tool_calls: Vec::new(),
                    approval_requests: Vec::new(),
                    context_token_estimate: None,
                },
            });
        }

        let provider_request_id = format!("mcpr_{}", request.run_id.as_u64());
        let arguments = format!("{{\"run\":{}}}", request.run_id.as_u64());
        let arguments_ref = self
            .blobs
            .put_bytes(arguments.clone().into_bytes())
            .await
            .map_err(io_error)?;
        let opaque_ref = self
            .blobs
            .put_bytes(
                serde_json::to_vec(&serde_json::json!({
                    "id": provider_request_id.clone(),
                    "type": "mcp_approval_request",
                    "server_label": "approval-test",
                    "name": "send",
                    "arguments": arguments,
                }))
                .map_err(io_error)?,
            )
            .await
            .map_err(io_error)?;
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: vec![ContextEntryInput {
                kind: ContextEntryKind::ProviderOpaque,
                content: harness::ContentRef {
                    content_ref: opaque_ref,
                    media_type: Some("application/json".to_owned()),
                    provider_kind: Some(
                        llm_clients::content::OPENAI_RESPONSES_MCP_APPROVAL_REQUEST_PROVIDER_KIND
                            .to_owned(),
                    ),
                },
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: Some(format!("approval-request-{}", request.run_id.as_u64())),
                finish: LlmFinish::Stop,
                usage: None,
                tool_calls: Vec::new(),
                approval_requests: vec![ObservedApprovalRequest {
                    subject: InteractionSubject::McpToolCall {
                        server_id: "approval-test".to_owned(),
                        server_label: "approval-test".to_owned(),
                        tool_name: "send".to_owned(),
                        arguments_ref,
                    },
                    continuation: InteractionContinuation::ProviderMcp {
                        provider_request_id,
                    },
                }],
                context_token_estimate: None,
            },
        })
    }
}

async fn run_approval_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client, store)
        .with_task_queue(task_queue)
        .build();
    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        config: Some(
            SessionConfig {
                model: Some(model_to_api(&model)),
                ..SessionConfig::default()
            }
            .into(),
        ),
        profile: None,
        delete_after_close_ms: None,
        integration: None,
    })
    .await?;

    for (index, decision) in [InteractionAction::Accept, InteractionAction::Decline]
        .into_iter()
        .enumerate()
    {
        let started = api
            .start_run(RunStartParams {
                session_id: session_id.as_str().to_owned(),
                source: RunStartSource::Input {
                    items: vec![InputItem::Text {
                        provenance_ref: None,
                        origin: None,
                        text: format!("approval test {index}"),
                    }],
                },
                submission_id: None,
                config: None,
                notify_on_terminal: None,
            })
            .await?;
        let pending =
            wait_for_temporal_pending_approval(&api, &session_id, &started.run.id).await?;
        assert_eq!(pending.interaction_id, format!("interaction_{}", index + 1));
        let decided = api
            .respond_interactions(InteractionsRespondParams {
                session_id: session_id.as_str().to_owned(),
                responses: vec![InteractionResponseInput {
                    interaction_id: pending.interaction_id,
                    action: decision,
                    values: Default::default(),
                    note: (decision == InteractionAction::Decline)
                        .then(|| "operator declined this call".to_owned()),
                }],
            })
            .await?;
        assert_eq!(decided.results.len(), 1);
        assert_eq!(
            decided.results[0].status,
            InteractionResponseStatus::Responded
        );

        let terminal = wait_for_terminal_run(&api, &session_id, &started.run.id).await?;
        let output = final_assistant_text(&terminal).expect("approval continuation output");
        assert!(output.contains(match decision {
            InteractionAction::Accept => "approve=true",
            InteractionAction::Decline => "approve=false",
        }));
        assert!(terminal.pending_interactions.is_empty());
    }

    let events = api
        .read_session_events(SessionEventsReadParams {
            direction: Default::default(),
            before: None,
            session_id: session_id.as_str().to_owned(),
            after: None,
            limit: Some(500),
            wait_ms: None,
        })
        .await?;
    let decisions = events
        .events
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                api::SessionEventKindView::InteractionResponded { .. }
            )
        })
        .count();
    assert_eq!(decisions, 2);
    Ok(())
}

async fn wait_for_temporal_pending_approval(
    api: &GatewayAgentApi,
    session_id: &SessionId,
    run_id: &str,
) -> anyhow::Result<api::InteractionView> {
    let mut pending = wait_for_temporal_pending_approvals(api, session_id, run_id).await?;
    Ok(pending.remove(0))
}

async fn wait_for_temporal_pending_approvals(
    api: &GatewayAgentApi,
    session_id: &SessionId,
    run_id: &str,
) -> anyhow::Result<Vec<api::InteractionView>> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let session = api
                .read_session(SessionReadParams {
                    session_id: session_id.as_str().to_owned(),
                    run_limit: None,
                })
                .await?
                .session;
            if let Some(run) = session.runs.iter().find(|run| run.id == run_id)
                && run.status == api::RunStatus::Parked
                && !run.pending_interactions.is_empty()
            {
                return Ok(run.pending_interactions.clone());
            }
            if let Some(run) = session.runs.iter().find(|run| run.id == run_id)
                && matches!(
                    run.status,
                    api::RunStatus::Completed | api::RunStatus::Failed | api::RunStatus::Cancelled
                )
            {
                let detail = read_run(api, session_id, run_id).await?;
                anyhow::bail!(
                    "run became terminal before approval: status={:?}, output={:?}, batches={:?}",
                    run.status,
                    detail.as_ref().and_then(final_assistant_text),
                    detail.as_ref().map(|run| &run.tool_batches)
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for pending approval"))?
}

async fn run_runtime_mcp_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
    server_id: String,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = Arc::new(
        GatewayAgentApi::builder(client.clone(), store)
            .with_task_queue(task_queue)
            .build(),
    );
    let configurator = LiveConfigurator::start(api.clone()).await?;
    let selected_tool = "lightspeed_models_list";
    assert!(expected_configurator_tool_names()?.contains(selected_tool));
    api.put_mcp_server(McpServerPutParams {
        server: McpServerInput {
            server_id: server_id.clone(),
            display_name: Some("Runtime Configurator".to_owned()),
            server_url: configurator.mcp_url.clone(),
            default_server_label: "runtime_configurator".to_owned(),
            description: Some("Read and configure this Lightspeed universe".to_owned()),
            allowed_tools: None,
            execution: api::RemoteMcpExecution::Runtime,
            exposure: api::RemoteMcpExposure::Search,
            approval: RemoteMcpApprovalPolicy::Always,
            defer_loading: None,
            allow_private_network: true,
            auth_policy: api::McpServerAuthPolicy::None,
            credential: None,
            headers: Default::default(),
            status: McpServerStatus::Active,
        },
        expected_revision: None,
    })
    .await?;

    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        config: Some(
            SessionConfig {
                model: Some(model_to_api(&model)),
                features: Some(FeaturesConfig {
                    mcp: Some(api::McpFeature {
                        environment: None,
                        version: api::CURRENT_FEATURE_VERSION,
                        servers: vec![api::McpServerAttachment {
                            server_id: server_id.clone(),
                            tools: None,
                        }],
                    }),
                    ..FeaturesConfig::default()
                }),
                ..SessionConfig::default()
            }
            .into(),
        ),
        profile: None,
        delete_after_close_ms: None,
        integration: None,
    })
    .await?;
    let started = api
        .start_run(RunStartParams {
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "List the configured models through the Configurator MCP".to_owned(),
                }],
            },
            submission_id: None,
            config: None,
            notify_on_terminal: None,
        })
        .await?;
    let pending = wait_for_temporal_pending_approval(&api, &session_id, &started.run.id).await?;
    match &pending.subject {
        api::InteractionSubjectView::McpToolCall {
            server_id: actual_server,
            tool_name,
            ..
        } => {
            assert_eq!(actual_server, &server_id);
            assert_eq!(tool_name, selected_tool);
        }
        subject => anyhow::bail!("expected an MCP tool approval, got {subject:?}"),
    }
    api.respond_interactions(InteractionsRespondParams {
        session_id: session_id.as_str().to_owned(),
        responses: vec![InteractionResponseInput {
            interaction_id: pending.interaction_id,
            action: InteractionAction::Accept,
            values: Default::default(),
            note: None,
        }],
    })
    .await?;
    let terminal = wait_for_terminal_run(&api, &session_id, &started.run.id).await?;
    let output = final_assistant_text(&terminal).expect("runtime MCP final output");
    assert!(output.contains("runtime MCP completed"));

    api.delete_mcp_server(McpServerDeleteParams { server_id })
        .await?;
    let handle = live_workflow_handle(&client, &session_id)?;
    let _ = handle
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("runtime MCP live test cleanup")
                .build(),
        )
        .await;
    Ok(())
}

async fn run_mcp_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = Arc::new(
        GatewayAgentApi::builder(client.clone(), store)
            .with_task_queue(task_queue)
            .build(),
    );
    let configurator = LiveConfigurator::start(api.clone()).await?;
    let server_id = format!("crm_{}", uuid::Uuid::new_v4().simple());
    let selected_tool = "lightspeed_models_list".to_owned();

    let created = api
        .put_mcp_server(McpServerPutParams {
            server: McpServerInput {
                server_id: server_id.clone(),
                display_name: Some("CRM".to_owned()),
                server_url: configurator.mcp_url.clone(),
                default_server_label: "crm".to_owned(),
                description: Some("CRM MCP server".to_owned()),
                allowed_tools: Some(vec![selected_tool.clone()]),
                execution: api::RemoteMcpExecution::Provider,
                exposure: api::RemoteMcpExposure::Inject,
                approval: RemoteMcpApprovalPolicy::Never,
                defer_loading: Some(true),
                allow_private_network: true,
                auth_policy: api::McpServerAuthPolicy::None,
                credential: None,
                headers: Default::default(),
                status: McpServerStatus::Active,
            },
            expected_revision: None,
        })
        .await?;
    assert_eq!(created.server.server_id, server_id);
    assert_eq!(created.server.revision, 1);

    let read = api
        .read_mcp_server(McpServerReadParams {
            server_id: server_id.clone(),
        })
        .await?;
    assert_eq!(read.server.default_server_label, "crm");

    let discovered = api
        .discover_mcp_server_tools(McpServerToolsDiscoverParams {
            server_id: server_id.clone(),
        })
        .await?;
    let tools = match discovered {
        McpServerToolsDiscoverResponse::Success { tools } => tools,
        McpServerToolsDiscoverResponse::Failure { code, message, .. } => {
            anyhow::bail!("Configurator discovery failed with {code:?}: {message}")
        }
    };
    let discovered_names: BTreeSet<_> = tools.into_iter().map(|tool| tool.name).collect();
    assert_eq!(
        discovered_names,
        expected_configurator_tool_names()?,
        "live discovery must match the generated Configurator registry"
    );
    assert!(discovered_names.contains(&selected_tool));

    let listed = api
        .list_mcp_servers(McpServerListParams {
            status: Some(McpServerStatus::Active),
        })
        .await?;
    assert!(
        listed
            .servers
            .iter()
            .any(|server| server.server_id == server_id)
    );

    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        config: Some(
            SessionConfig {
                model: Some(model_to_api(&model)),
                ..SessionConfig::default()
            }
            .into(),
        ),
        profile: None,
        delete_after_close_ms: None,
        integration: None,
    })
    .await?;

    // Link declaratively: put the session config back with the MCP server
    // declared in features.mcp, merged into the existing config document.
    let session = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?
        .session;
    let mut linked_config = session
        .config
        .clone()
        .and_then(api::SessionConfigDocument::into_core)
        .expect("session config");
    let mut features = linked_config.features.clone().unwrap_or_default();
    features.mcp = Some(api::McpFeature {
        environment: None,
        version: api::CURRENT_FEATURE_VERSION,
        servers: vec![api::McpServerAttachment {
            server_id: server_id.clone(),
            tools: None,
        }],
    });
    linked_config.features = Some(features);
    let linked = api
        .put_session_config(SessionConfigPutParams {
            session_id: session_id.as_str().to_owned(),
            expected_config_revision: Some(session.config_revision),
            config: linked_config.clone().into(),
        })
        .await?;
    let linked_view = read_session_view(&api, &session_id).await?;
    // The toolset entry is named after the model-facing server label, not
    // the record id: `crm` links as `mcp_crm`.
    let tool_id = "mcp_crm".to_owned();
    assert!(
        linked_view
            .active_tools
            .tools
            .iter()
            .any(|tool| tool.tool_id == tool_id),
        "declared MCP tool should materialize into the session toolset"
    );

    let mcp_tools: Vec<_> = linked_view
        .active_tools
        .tools
        .iter()
        .filter(|tool| matches!(tool.kind, api::ToolKindView::RemoteMcp { .. }))
        .collect();
    assert_eq!(mcp_tools.len(), 1);
    let tool = mcp_tools[0];
    assert_eq!(tool.tool_id, tool_id);
    let api::ToolKindView::RemoteMcp {
        server_label,
        allowed_tools,
        approval,
        defer_loading,
        ..
    } = &tool.kind
    else {
        panic!("expected remote MCP tool kind");
    };
    assert_eq!(server_label, "crm");
    assert_eq!(allowed_tools, &Some(vec![selected_tool]));
    assert_eq!(*approval, RemoteMcpApprovalPolicy::Never);
    assert_eq!(*defer_loading, Some(true));

    // Unlink declaratively: put the config again without the server.
    let mut unlinked_config = linked_config;
    if let Some(features) = unlinked_config.features.as_mut() {
        features.mcp = None;
    }
    api.put_session_config(SessionConfigPutParams {
        session_id: session_id.as_str().to_owned(),
        expected_config_revision: Some(linked.session.config_revision),
        config: unlinked_config.into(),
    })
    .await?;
    let unlinked_view = read_session_view(&api, &session_id).await?;
    assert!(
        unlinked_view
            .active_tools
            .tools
            .iter()
            .all(|tool| tool.tool_id != tool_id),
        "undeclared MCP tool should be removed from the session toolset"
    );
    assert!(
        unlinked_view
            .active_tools
            .tools
            .iter()
            .all(|tool| !matches!(tool.kind, api::ToolKindView::RemoteMcp { .. })),
        "no remote MCP tools should remain after undeclaring"
    );

    let deleted = api
        .delete_mcp_server(McpServerDeleteParams { server_id })
        .await?;
    assert_eq!(deleted.server.default_server_label, "crm");

    let handle = live_workflow_handle(&client, &session_id)?;
    let _ = handle
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("agent MCP live test cleanup")
                .build(),
        )
        .await;
    Ok(())
}

struct LiveConfigurator {
    child: tokio::process::Child,
    gateway_task: tokio::task::JoinHandle<()>,
    mcp_url: String,
}

impl LiveConfigurator {
    async fn start(api: Arc<GatewayAgentApi>) -> anyhow::Result<Self> {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(std::path::Path::parent)
            .expect("temporal-runtime crate must be inside the workspace")
            .to_owned();
        let tsx = repo_root.join("node_modules/.bin/tsx");
        if !tsx.is_file() {
            anyhow::bail!(
                "Configurator live test requires npm install (missing {})",
                tsx.display()
            );
        }

        let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let gateway_address = gateway_listener.local_addr()?;
        let gateway = gateway_router(
            Arc::new(GatewayState::for_api(api)),
            DEFAULT_MAX_REQUEST_BODY_BYTES,
            temporal_runtime::gateway::GatewayRoutes::ALL,
        );
        let gateway_task = tokio::spawn(async move {
            let _ = axum::serve(gateway_listener, gateway).await;
        });

        let configurator_port = reserve_loopback_port()?;
        let mut child = tokio::process::Command::new(&tsx)
            .arg("platform/configurator-mcp/src/bin.ts")
            .current_dir(&repo_root)
            .env("LIGHTSPEED_AUTH_MODE", "single")
            .env("LIGHTSPEED_CONFIGURATOR_MCP_BIND_HOST", "127.0.0.1")
            .env(
                "LIGHTSPEED_CONFIGURATOR_MCP_BIND_PORT",
                configurator_port.to_string(),
            )
            .env(
                "LIGHTSPEED_CONFIGURATOR_MCP_API_URL",
                format!("http://{gateway_address}"),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let base_url = format!("http://127.0.0.1:{configurator_port}");
        let health_url = format!("{base_url}/health");
        let http = reqwest::Client::new();
        let mut ready = false;
        for _ in 0..100 {
            if child.try_wait()?.is_some() {
                anyhow::bail!("Configurator exited before becoming ready");
            }
            if http
                .get(&health_url)
                .send()
                .await
                .is_ok_and(|response| response.status().is_success())
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !ready {
            anyhow::bail!("Configurator did not become ready at {health_url}");
        }

        Ok(Self {
            child,
            gateway_task,
            mcp_url: format!("{base_url}/mcp"),
        })
    }
}

impl Drop for LiveConfigurator {
    fn drop(&mut self) {
        self.gateway_task.abort();
        let _ = self.child.start_kill();
    }
}

fn reserve_loopback_port() -> anyhow::Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn expected_configurator_tool_names() -> anyhow::Result<BTreeSet<String>> {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("temporal-runtime crate must be inside the workspace")
        .to_owned();
    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(
        repo_root.join("crates/api/contract/http.json"),
    )?)?;
    let filter: serde_json::Value = serde_json::from_slice(&std::fs::read(
        repo_root.join("platform/configurator-mcp/tool-filter.json"),
    )?)?;
    let excluded: BTreeSet<_> = filter["excludeMethods"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("Configurator filter has no excludeMethods array"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("Configurator filter contains a non-string method"))
        })
        .collect::<anyhow::Result<_>>()?;
    manifest["operations"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("HTTP catalog has no operations array"))?
        .iter()
        // Configurator offers the universe's methods and the vault methods,
        // which it addresses at the universe's own vault.
        .filter(|entry| matches!(entry["scope"].as_str(), Some("universe" | "vault")))
        .filter_map(|entry| entry["operationId"].as_str())
        .filter(|method| !excluded.contains(*method))
        .map(|method| {
            let suffix: String = method
                .chars()
                .map(|character| {
                    if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                        character
                    } else {
                        '_'
                    }
                })
                .collect();
            Ok(format!("lightspeed_{suffix}"))
        })
        .collect()
}

/// Scripted model for the mixed-batch scenario: schedule a timer, then emit
/// one turn holding both the `await` on that timer and an injected runtime MCP
/// call, then summarize every tool result it can see.
#[derive(Clone)]
struct MixedBatchScriptedLlm {
    blobs: Arc<dyn BlobStore>,
    server_id: String,
    selected_tool: String,
}

const MIXED_SLEEP_CALL_ID: &str = "mixed_sleep";
const MIXED_AWAIT_CALL_ID: &str = "mixed_await";
const MIXED_MCP_CALL_ID: &str = "mixed_mcp";
const MIXED_MCP_SIBLING_CALL_ID: &str = "mixed_mcp_sibling";

fn parse_timer_promise(sleep_result: &str) -> Option<String> {
    // "Timer scheduled for N ms (promise promise_1). Await it with ..."
    let start = sleep_result.find("(promise ")? + "(promise ".len();
    let end = sleep_result[start..].find(')')? + start;
    Some(sleep_result[start..end].to_owned())
}

#[async_trait]
impl CoreAgentLlm for MixedBatchScriptedLlm {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let tool_results = request
            .request
            .context
            .entries
            .iter()
            .filter_map(|entry| match &entry.kind {
                ContextEntryKind::ToolResult { call_id, .. } => {
                    Some((call_id.clone(), entry.content.content_ref.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        match tool_results.as_slice() {
            [] => {
                self.tool_calls(
                    &request,
                    vec![(SLEEP_TOOL_NAME, MIXED_SLEEP_CALL_ID, json!({"ms": 1500}))],
                )
                .await
            }
            [(call_id, result_ref)] if call_id.as_str() == MIXED_SLEEP_CALL_ID => {
                let text = self.blobs.read_text(result_ref).await.map_err(io_error)?;
                let promise =
                    parse_timer_promise(&text).ok_or_else(|| CoreAgentIoError::Failed {
                        message: format!("sleep result did not name a promise: {text}"),
                    })?;
                let injected = self.injected_tool_name(&request)?;
                self.tool_calls(
                    &request,
                    vec![
                        (
                            AWAIT_TOOL_NAME,
                            MIXED_AWAIT_CALL_ID,
                            json!({"promises": [promise], "mode": "all", "timeout_ms": 60_000}),
                        ),
                        (injected.as_str(), MIXED_MCP_CALL_ID, json!({})),
                        (injected.as_str(), MIXED_MCP_SIBLING_CALL_ID, json!({})),
                    ],
                )
                .await
            }
            results => {
                let mut texts = Vec::with_capacity(results.len());
                for (call_id, result_ref) in results {
                    let text = self.blobs.read_text(result_ref).await.map_err(io_error)?;
                    texts.push(format!("{call_id}={text}"));
                }
                self.final_result(
                    &request,
                    format!("mixed runtime MCP batch completed: {}", texts.join(" | ")),
                )
                .await
            }
        }
    }
}

impl MixedBatchScriptedLlm {
    fn injected_tool_name(
        &self,
        request: &LlmGenerationRequest,
    ) -> Result<String, CoreAgentIoError> {
        scripted_injected_tool(request, &self.server_id, &self.selected_tool)
            .map(|binding| binding.tool_name.to_string())
            .ok_or_else(|| CoreAgentIoError::Failed {
                message: format!(
                    "mixed batch scripted model expected the {} MCP server tool",
                    self.server_id
                ),
            })
    }

    async fn tool_calls(
        &self,
        request: &LlmGenerationRequest,
        calls: Vec<(&str, &str, Value)>,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let mut context_entries = Vec::with_capacity(calls.len());
        let mut tool_calls = Vec::with_capacity(calls.len());
        for (tool, call_id, arguments) in calls {
            let arguments_ref = self
                .blobs
                .put_bytes(serde_json::to_vec(&arguments).map_err(io_error)?)
                .await
                .map_err(io_error)?;
            let call_id = ToolCallId::new(call_id);
            let tool_name = ToolName::new(tool);
            context_entries.push(ContextEntryInput {
                kind: ContextEntryKind::ToolCall {
                    call_id: call_id.clone(),
                    name: tool_name.clone(),
                },
                content: harness::ContentRef {
                    content_ref: arguments_ref.clone(),
                    media_type: Some("application/json".to_owned()),
                    provider_kind: Some("mixed-batch-script".to_owned()),
                },
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            });
            let binding = scripted_injected_tool(request, &self.server_id, &self.selected_tool)
                .filter(|binding| binding.tool_name == tool_name);
            tool_calls.push(ObservedToolCall {
                call_id,
                target: binding.map(|b| b.target).or_else(|| {
                    test_support::scripted_tool_id(request, tool_name.as_str()).map(Into::into)
                }),
                tool_name,
                provider_kind: Some("mixed-batch-script".to_owned()),
                arguments_ref,
                native_call_ref: None,
            });
        }
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries,
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: Some(format!("mixed-batch-{}", request.turn_id.as_u64())),
                finish: LlmFinish::ToolCalls,
                usage: None,
                tool_calls,
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        })
    }

    async fn final_result(
        &self,
        request: &LlmGenerationRequest,
        text: String,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let content_ref = self
            .blobs
            .put_bytes(text.into_bytes())
            .await
            .map_err(io_error)?;
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: vec![ContextEntryInput {
                kind: ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant,
                },
                content: harness::ContentRef {
                    content_ref,
                    media_type: Some("text/plain".to_owned()),
                    provider_kind: Some("mixed-batch-script".to_owned()),
                },
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: Some(format!(
                    "mixed-batch-final-{}",
                    request.turn_id.as_u64()
                )),
                finish: LlmFinish::Stop,
                usage: None,
                tool_calls: Vec::new(),
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        })
    }
}

async fn run_mixed_batch_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
    server_id: String,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = Arc::new(
        GatewayAgentApi::builder(client.clone(), store)
            .with_task_queue(task_queue)
            .build(),
    );
    let configurator = LiveConfigurator::start(api.clone()).await?;
    let selected_tool = "lightspeed_models_list";
    assert!(expected_configurator_tool_names()?.contains(selected_tool));
    api.put_mcp_server(McpServerPutParams {
        server: McpServerInput {
            server_id: server_id.clone(),
            display_name: Some("Runtime Mixed Configurator".to_owned()),
            server_url: configurator.mcp_url.clone(),
            default_server_label: "runtime_mixed".to_owned(),
            description: Some("Read this Lightspeed universe".to_owned()),
            allowed_tools: Some(vec![selected_tool.to_owned()]),
            execution: api::RemoteMcpExecution::Runtime,
            exposure: api::RemoteMcpExposure::Inject,
            approval: RemoteMcpApprovalPolicy::Always,
            defer_loading: None,
            allow_private_network: true,
            auth_policy: api::McpServerAuthPolicy::None,
            credential: None,
            headers: Default::default(),
            status: McpServerStatus::Active,
        },
        expected_revision: None,
    })
    .await?;

    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        config: Some(
            SessionConfig {
                model: Some(model_to_api(&model)),
                features: Some(FeaturesConfig {
                    timers: Some(TimersFeature {
                        version: api::CURRENT_FEATURE_VERSION,
                    }),
                    mcp: Some(api::McpFeature {
                        environment: None,
                        version: api::CURRENT_FEATURE_VERSION,
                        servers: vec![api::McpServerAttachment {
                            server_id: server_id.clone(),
                            tools: None,
                        }],
                    }),
                    ..FeaturesConfig::default()
                }),
                ..SessionConfig::default()
            }
            .into(),
        ),
        profile: None,
        delete_after_close_ms: None,
        integration: None,
    })
    .await?;
    let started = api
        .start_run(RunStartParams {
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "Schedule a timer, then await it while listing models".to_owned(),
                }],
            },
            submission_id: None,
            config: None,
            notify_on_terminal: None,
        })
        .await?;

    // The mixed batch parks once for both MCP approvals; the await sibling
    // neither fails nor defers ahead of the decisions.
    let pending = wait_for_temporal_pending_approvals(&api, &session_id, &started.run.id).await?;
    assert_eq!(pending.len(), 2, "{pending:?}");
    for approval in &pending {
        match &approval.subject {
            api::InteractionSubjectView::McpToolCall {
                server_id: actual_server,
                tool_name,
                ..
            } => {
                assert_eq!(actual_server, &server_id);
                assert_eq!(tool_name, selected_tool);
            }
            subject => anyhow::bail!("expected an MCP tool approval, got {subject:?}"),
        }
    }
    api.respond_interactions(InteractionsRespondParams {
        session_id: session_id.as_str().to_owned(),
        responses: pending
            .into_iter()
            .map(|approval| InteractionResponseInput {
                interaction_id: approval.interaction_id,
                action: InteractionAction::Accept,
                values: Default::default(),
                note: None,
            })
            .collect(),
    })
    .await?;

    let terminal = wait_for_terminal_run(&api, &session_id, &started.run.id).await?;
    let output = final_assistant_text(&terminal).expect("mixed batch final output");
    assert!(
        output.contains("mixed runtime MCP batch completed"),
        "unexpected final output: {output}"
    );
    for call_id in [
        MIXED_SLEEP_CALL_ID,
        MIXED_AWAIT_CALL_ID,
        MIXED_MCP_CALL_ID,
        MIXED_MCP_SIBLING_CALL_ID,
    ] {
        let call = terminal
            .tool_batches
            .iter()
            .flat_map(|batch| &batch.calls)
            .find(|call| call.call_id == call_id)
            .expect("mixed batch call");
        assert_eq!(call.status, api::ToolItemStatus::Succeeded, "{call:?}");
        assert!(
            call.tool_id.is_some(),
            "mixed batch call must retain its admitted identity"
        );
        assert!(
            output.contains(&format!("{call_id}=")),
            "final output lacks the {call_id} result: {output}"
        );
    }
    assert!(
        !output.contains("unknown tool") && !output.contains("requires batch-unit execution"),
        "a call fell through to the wrong runtime: {output}"
    );
    assert!(terminal.pending_interactions.is_empty());

    api.delete_mcp_server(McpServerDeleteParams { server_id })
        .await?;
    let handle = live_workflow_handle(&client, &session_id)?;
    let _ = handle
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("runtime MCP mixed batch live test cleanup")
                .build(),
        )
        .await;
    Ok(())
}
