//! Code-mode integration with runtime MCP, commands on a registered environment, and
//! real agent sessions. Only model generation and the remote MCP service
//! are scripted; all Lightspeed workflows, activities, and JS are production.

#[path = "support/code_log.rs"]
mod code_log;
mod support;

use std::{
    collections::BTreeMap,
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use api::{AgentApiService, DeploymentApiService, VaultApiService as _};
use async_trait::async_trait;
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use harness::{
    ContextEntryInput, ContextEntryKind, ContextMessageRole, CoreAgentIoError, CoreAgentLlm,
    LlmFinish, LlmGenerationFacts, LlmGenerationRequest, LlmGenerationResult, LlmGenerationStatus,
    ObservedToolCall, SessionId, ToolCallId, ToolName,
    storage::{BlobStore, ReadSessionEvents, SessionStore},
};
use serde_json::{Value, json};
use support::live::{
    LIVE_TEST_LOCK, require_storage_live_env, run_with_live_worker_builder, seed_agent_default,
    start_text_run, wait_for_terminal_run,
};
use temporal_runtime::{
    DeploymentStores, GatewayAuthMode, UniverseRuntime,
    agents::AgentApiSubagentRuntime,
    environments::gateway::EnvironmentGatewayClientConfig,
    gateway::{
        DEFAULT_MAX_REQUEST_BODY_BYTES, GatewayAgentApi, GatewayDeploymentApi, GatewayRoutes,
        GatewayState, gateway_router, request_context::with_request_context,
    },
    worker::{
        ActivityState, CodeWorkerActivities, SessionTools, WorkerActivities, code_worker,
        worker_runtime,
    },
};
use temporal_workflow::{
    CodeToolCallOutcomeStatus, CodeToolScopeReport, ReducedSession, reduce_session_entries_from,
};
use tokio::sync::Mutex;

struct Tasks(Vec<tokio::task::AbortHandle>);
impl Drop for Tasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

struct ScriptedLlm(Arc<store_pg::PgStore>);

#[async_trait]
impl CoreAgentLlm for ScriptedLlm {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let user = request
            .request
            .context
            .entries
            .iter()
            .rev()
            .find(|entry| {
                matches!(
                    entry.kind,
                    ContextEntryKind::Message {
                        role: ContextMessageRole::User
                    }
                )
            })
            .ok_or_else(|| io_error("missing scripted user input"))?;
        let input = self
            .0
            .read_text(&user.content.content_ref)
            .await
            .map_err(io_error)?;
        let complete = request
            .request
            .context
            .entries
            .iter()
            .any(|entry| matches!(entry.kind, ContextEntryKind::ToolResult { .. }));
        // Child sessions answer their actual brief. They have no code-mode grant.
        let child = input.starts_with("CHILD:");
        let value = if child {
            input.into_bytes()
        } else if complete {
            b"code capabilities complete".to_vec()
        } else {
            serde_json::to_vec(&json!({"code":input})).map_err(io_error)?
        };
        let reference = self.0.put_bytes(value).await.map_err(io_error)?;
        let (kind, finish, calls) = if child || complete {
            (
                ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant,
                },
                LlmFinish::Stop,
                vec![],
            )
        } else {
            let tool_id = test_support::scripted_tool_id(&request, "code_execute")
                .ok_or_else(|| io_error("code_execute is not advertised"))?;
            let call_id = ToolCallId::new("code-capabilities-call");
            let name = ToolName::new("code_execute");
            (
                ContextEntryKind::ToolCall {
                    call_id: call_id.clone(),
                    name: name.clone(),
                },
                LlmFinish::ToolCalls,
                vec![ObservedToolCall {
                    call_id,
                    target: Some(tool_id.into()),
                    tool_name: name,
                    provider_kind: None,
                    arguments_ref: reference.clone(),
                    native_call_ref: None,
                }],
            )
        };
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: vec![ContextEntryInput {
                kind,
                content: harness::ContentRef::text(reference),
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: None,
                finish,
                usage: None,
                tool_calls: calls,
                approval_requests: vec![],
                context_token_estimate: None,
            },
        })
    }
}

fn io_error(error: impl std::fmt::Display) -> CoreAgentIoError {
    CoreAgentIoError::Failed {
        message: error.to_string(),
    }
}

struct Fixture {
    api: Arc<GatewayAgentApi>,
    store: Arc<store_pg::PgStore>,
    session: SessionId,
    environment: Option<String>,
    root: std::path::PathBuf,
}

impl Fixture {
    async fn run(
        &self,
        mut document: api::ProfileDocument,
        source: &str,
    ) -> anyhow::Result<(Value, CodeToolScopeReport)> {
        document.config.tools.code_mode = Some(api::CodeMode {
            timeout_ms: Some(60_000),
            max_tool_calls: None,
        });
        let profile = self
            .api
            .create_profile(api::ProfileCreateParams {
                profile: api::AgentProfileInput {
                    profile_id: api::ProfileId::new(format!("parent_{}", self.session)),
                    display_name: None,
                    description: None,
                    document,
                },
            })
            .await?
            .profile;
        self.api
            .start_session(api::SessionStartParams {
                session_id: Some(self.session.to_string()),
                profile: Some(api::SessionProfile {
                    profile_id: profile.profile_id,
                    revision: None,
                    follow: false,
                }),
                ..Default::default()
            })
            .await?;
        let run = start_text_run(&self.api, &self.session, source).await?;
        let completed = wait_for_terminal_run(&self.api, &self.session, &run.id).await?;
        anyhow::ensure!(
            completed.status == api::RunStatus::Completed,
            "{completed:#?}"
        );
        let calls: Vec<_> = completed
            .tool_batches
            .iter()
            .flat_map(|batch| &batch.calls)
            .collect();
        anyhow::ensure!(
            calls.len() == 1 && calls[0].tool_name == "code_execute",
            "expected a single outer code call: {calls:#?}"
        );
        let mut reduced = ReducedSession::default();
        let mut after = None;
        loop {
            let page = self
                .store
                .read_after(ReadSessionEvents {
                    session_id: self.session.clone(),
                    after,
                    limit: 1000,
                })
                .await?;
            reduced = reduce_session_entries_from(reduced, &page.entries)?;
            if page.complete {
                break;
            }
            after = page.next_after;
        }
        let state = reduced.core_state;
        let result = state.context.entries.iter().find(|entry| matches!(&entry.kind, ContextEntryKind::ToolResult { call_id, .. } if call_id.as_str() == "code-capabilities-call"))
            .ok_or_else(|| anyhow::anyhow!("missing outer code result"))?;
        let model: Value =
            serde_json::from_slice(&self.store.read_bytes(&result.content.content_ref).await?)?;
        anyhow::ensure!(model["status"] == "succeeded", "code failed: {model}");
        let report_ref = harness::BlobRef::parse(
            model["report_ref"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing detailed report"))?,
        )?;
        let detail: Value = serde_json::from_slice(&self.store.read_bytes(&report_ref).await?)?;
        let scope: CodeToolScopeReport = serde_json::from_value(detail["scope"].clone())?;
        anyhow::ensure!(
            scope.closed && scope.calls.values().all(|call| call.status.is_terminal()),
            "scope not settled: {scope:?}"
        );
        Ok((model, scope))
    }
}

async fn scenario<F, Fut>(environment: bool, check: F) -> anyhow::Result<()>
where
    F: FnOnce(Fixture) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let client = temporal_workflow::connect_temporal(
        &temporal_workflow::TemporalConnectionConfig::from_env()?,
    )
    .await?;
    let universe = uuid::Uuid::new_v4();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let base_url = format!("http://{address}");
    let runtime = Arc::new(UniverseRuntime::new(
        client,
        format!("code-capabilities-{universe}"),
        Some(base_url.clone()),
        DeploymentStores::from_env().await?,
    )?);
    with_request_context(
        support::live::local_request_context_for(api::AccessScope::Deployment).await?,
        GatewayDeploymentApi::new(runtime.clone()).create_universe(
            api::DeploymentUniverseCreateParams {
                vaults: Vec::new(),
                handle: None,
                universe_id: universe.to_string(),
                metadata: Default::default(),
                protected: false,
                expires_at_ms: None,
            },
        ),
    )
    .await?;
    let gateway = EnvironmentGatewayClientConfig::new(
        &base_url,
        runtime.environment_gateway().deployment_token(),
    );
    let state = Arc::new(GatewayState::multi(
        GatewayAuthMode::Single {
            universe_id: universe,
        },
        runtime.clone(),
        base_url,
    ));
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            gateway_router(state, DEFAULT_MAX_REQUEST_BODY_BYTES, GatewayRoutes::ALL),
        )
        .await
    });
    let mut tasks = Tasks(vec![task.abort_handle()]);
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let daemon_state = tempfile::tempdir()?;
    let context = support::live::local_request_context_for(api::AccessScope::Universe {
        universe_id: universe,
    })
    .await?;
    let result = with_request_context(context, Box::pin(async {
        let state = runtime.state_for(universe).await?;
        let store = state.store.clone();
        seed_agent_default(&store, &support::live::openai_live_model()).await?;
        let environment_id = if environment {
            let key = state.api.create_environment_registration_key(api::EnvironmentRegistrationKeyCreateParams {
                declared_only: false,
                registration_key_id: None,
                display_name:"Code capability test".into(), identity_mode:api::EnvironmentIdentityModeView::Ephemeral,
                max_active_environments:Some(1), ephemeral_disconnect_grace_ms:None, offline_close_after_ms:None, expires_at_ms:None,
            }).await?;
            let connect_url = format!("ws://{address}{}", environment_protocol::routes::CONNECT_PATH);
            let mut registration = environment_daemon::config::RegistrationConfig::new(connect_url.clone(), environment_daemon::upgrade::resolve_discovery_url(Some(&connect_url), None)?);
            registration.registration_key = Some(environment_protocol::bytes::SecretString::new(key.secret.0));
            let daemon = environment_daemon::DaemonRuntime::new(environment_daemon::config::DaemonConfig {
                listen:None, cwd:root.clone(), fs_root:root.clone(), state_dir:daemon_state.path().into(), read_only_fs:false, registration:Some(registration), scrubbed_env:vec![],
            })?;
            let task = tokio::spawn(environment_daemon::server::run(daemon));
            tasks.0.push(task.abort_handle());
            Some(tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let records = state.api.list_environments(api::EnvironmentListParams::default()).await?.environments;
                    if let Some(record) = records.into_iter().find(|record| record.state == api::EnvironmentStateView::Open) { return anyhow::Ok(record.environment_id); }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }).await??)
        } else { None };
        let code_queue = format!("code-capabilities-{universe}");
        let worker_code_queue = code_queue.clone();
        let worker_store = store.clone();
        let worker_gateway = gateway.clone();
        run_with_live_worker_builder(move |client, queue| async move {
            let api = Arc::new(GatewayAgentApi::builder(client.clone(), worker_store.clone()).with_task_queue(queue).with_code_task_queue(worker_code_queue.clone()).with_environment_gateway(worker_gateway.clone()).build());
            let hosted = Arc::new(SessionTools::from_pg_store(worker_store.clone()).with_environment_gateway(worker_gateway.clone()));
            let state = ActivityState::from_pg_store(worker_store.clone(), Arc::new(ScriptedLlm(worker_store.clone())), hosted.clone())
                .with_hosted_tools(hosted).with_workflow_tool_executions(client).with_code_task_queue(worker_code_queue)
                .with_subagent_runtime(Arc::new(AgentApiSubagentRuntime::new(api))).with_environment_gateway(worker_gateway)
                .with_runtime_mcp_from_pg_store(worker_store)?;
            Ok(WorkerActivities::for_universe(universe, state))
        }, move |client, queue, session| async move {
            let api = Arc::new(GatewayAgentApi::builder(client.clone(), store.clone()).with_task_queue(queue).with_code_task_queue(code_queue.clone()).with_environment_gateway(gateway).build());
            let worker_runtime = worker_runtime()?;
            let mut worker = code_worker(&worker_runtime, client, code_queue, CodeWorkerActivities::for_universe(universe, api.clone(), 2)?)?;
            let shutdown = worker.shutdown_handle();
            let worker_run = worker.run();
            tokio::pin!(worker_run);
            let body = Box::pin(async {
                let result = check(Fixture { api:api.clone(), store, session:session.clone(), environment:environment_id, root }).await;
                let _ = api.close_session(api::SessionCloseParams { session_id:session.to_string(), force:true }).await;
                result
            });
            let result = tokio::select! { result = body => result, result = &mut worker_run => Err(anyhow::anyhow!("code worker stopped early: {result:?}")) };
            shutdown();
            let stopped = tokio::time::timeout(Duration::from_secs(15), &mut worker_run).await;
            result?;
            stopped.map_err(|_| anyhow::anyhow!("code worker did not stop"))??;
            Ok(())
        }).await
    })).await;
    drop(tasks);
    let store = runtime.state_for(universe).await?.store.clone();
    runtime.evict(universe).await;
    support::live::remove_universe_rows(&store, universe).await?;
    result
}

#[derive(Default)]
struct McpState {
    calls: Vec<Value>,
    lists: usize,
}

async fn mcp_rpc(
    State(state): State<Arc<Mutex<McpState>>>,
    Json(request): Json<Value>,
) -> Response {
    let id = request["id"].clone();
    let result = match request["method"].as_str() {
        Some("initialize") => {
            json!({"protocolVersion":"2025-11-25", "capabilities":{"tools":{}}, "serverInfo":{"name":"code-capabilities", "version":"1"}})
        }
        Some("notifications/initialized") => return StatusCode::ACCEPTED.into_response(),
        Some("tools/list") => {
            state.lock().await.lists += 1;
            json!({"tools":[{
                "name":"echo", "description":"Echo the supplied value", "inputSchema":{"type":"object","properties":{"value":{"type":"string"}},"required":["value"],"additionalProperties":false},
                "outputSchema":{"type":"object","properties":{"echo":{"type":"string"}},"required":["echo"]}, "annotations":{"readOnlyHint":true}
            }]})
        }
        Some("tools/call") => {
            state.lock().await.calls.push(request["params"].clone());
            if request["params"]["name"] != "echo" {
                return StatusCode::BAD_REQUEST.into_response();
            }
            let value = request["params"]["arguments"]["value"]
                .as_str()
                .unwrap_or_default();
            if value == "fail" {
                json!({"content":[{"type":"text","text":"requested failure"}],"isError":true})
            } else {
                json!({"content":[{"type":"text","text":format!("echo:{value}")}], "structuredContent":{"echo":value}, "isError":false})
            }
        }
        _ => return Json(
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
        )
        .into_response(),
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal/PostgreSQL/MinIO and MCP private-network policy allowing loopback; run serially"]
async fn code_mode_discovers_and_calls_runtime_mcp_tools() -> anyhow::Result<()> {
    scenario(false, runtime_mcp_case).await
}

async fn runtime_mcp_case(fixture: Fixture) -> anyhow::Result<()> {
    let state = Arc::new(Mutex::new(McpState::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let app = Router::new()
        .route(
            "/mcp",
            post(mcp_rpc).delete(|| async { StatusCode::NO_CONTENT }),
        )
        .with_state(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let _tasks = Tasks(vec![server.abort_handle()]);
    for (id, exposure) in [
        ("injected", api::RemoteMcpExposure::Inject),
        ("discovered", api::RemoteMcpExposure::Search),
    ] {
        fixture
            .api
            .put_mcp_server(api::McpServerPutParams {
                server: api::McpServerInput {
                    server_id: id.into(),
                    display_name: None,
                    server_url: url.clone(),
                    default_server_label: id.into(),
                    description: None,
                    allowed_tools: None,
                    execution: api::RemoteMcpExecution::Runtime,
                    exposure,
                    approval: api::RemoteMcpApprovalPolicy::Never,
                    defer_loading: None,
                    allow_private_network: true,
                    auth_policy: api::McpServerAuthPolicy::None,
                    credential: None,
                    headers: Default::default(),
                    status: api::McpServerStatus::Active,
                },
                expected_revision: None,
            })
            .await?;
    }
    let document = serde_json::from_value(json!({"mcpServers": ["injected", "discovered"]}))?;
    let (model, scope) = fixture.run(document, r#"
            const found = await tools.mcp_find_tools({server:"discovered",query:"echo"});
            if (found.tools.length !== 1) throw new Error("missing discovered tool");
            const named = found.tools[0].name;
            const full = await tools.mcp_find_tools({server:"discovered",names:[named]});
            const definition = full.tools[0];
            if (definition.inputSchema.properties.value.type !== "string" || definition.outputSchema.properties.echo.type !== "string") throw new Error("lost MCP schemas");
            text({definition});
            const [direct, discovered] = await Promise.all([
                tools.mcp_injected__echo({value:"direct"}),
                tools.mcp_call({server:"discovered",tool:named,arguments:{value:"discovered"}})
            ]);
            let failed;
            try { await tools.mcp_call({server:"discovered",tool:named,arguments:{value:"fail"}}); }
            catch (error) { failed = {kind:error.kind, value:error.value}; }
            const recovered = await tools.mcp_call({server:"discovered",tool:named,arguments:{value:direct.structuredContent.echo + "+" + discovered.structuredContent.echo}});
            return {direct:direct.structuredContent.echo, discovered:discovered.structuredContent.echo, recovered:recovered.structuredContent.echo, failed, deferred:typeof tools.mcp_discovered__echo};
        "#).await?;
    let value = &model["return_value"];
    anyhow::ensure!(
        value["direct"] == "direct"
            && value["discovered"] == "discovered"
            && value["recovered"] == "direct+discovered",
        "{model}"
    );
    anyhow::ensure!(
        value["deferred"] == "undefined" && value["failed"]["kind"] == "tool_failed",
        "{model}"
    );
    anyhow::ensure!(
        model["output"][0]["definition"]["outputSchema"]["required"] == json!(["echo"]),
        "definition must reach outer model context: {model}"
    );
    anyhow::ensure!(
        scope.calls.len() == 6
            && scope
                .calls
                .values()
                .filter(|call| call.status == CodeToolCallOutcomeStatus::Failed)
                .count()
                == 1,
        "{scope:?}"
    );
    let state = state.lock().await;
    anyhow::ensure!(
        state.lists > 0 && state.calls.len() == 4,
        "expected real MCP discovery and exactly four remote calls: {:?}",
        state.calls
    );
    let values: Vec<_> = state
        .calls
        .iter()
        .map(|call| call["arguments"]["value"].as_str().unwrap())
        .collect();
    anyhow::ensure!(
        values.contains(&"direct")
            && values.contains(&"discovered")
            && values.contains(&"fail")
            && values.contains(&"direct+discovered"),
        "{values:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal/PostgreSQL/MinIO and a registered environment daemon; run serially"]
async fn a_program_runs_a_command_with_the_secrets_it_chooses() -> anyhow::Result<()> {
    scenario(true, |fixture| async move {
        let api = fixture.api;
        let environment_id = fixture.environment.expect("registered daemon");
        let vault = fixture.store.config().universe_id.to_string();
        let machine = api
            .read_environment(api::EnvironmentReadParams {
                environment_id: environment_id.clone(),
            })
            .await?
            .environment;
        let os = match std::env::consts::OS {
            "macos" => api::EnvironmentOsView::Macos,
            _ => api::EnvironmentOsView::Linux,
        };
        assert_eq!(machine.os, Some(os));

        let mut variables = BTreeMap::new();
        for (name, secret) in [
            ("LEDGER_PASSWORD", true),
            ("OTHER_SECRET", true),
            ("REGION", false),
        ] {
            let source = if secret {
                let credential_id = name.to_lowercase().replace('_', "-");
                api.create_credential(serde_json::from_value(json!({
                    "vault": vault,
                    "credentialId": credential_id,
                    "secret": format!("value-of-{name}"),
                    "exposure": "retrievable",
                }))?)
                .await?;
                json!({"type": "credential", "credentialId": credential_id})
            } else {
                json!({"type": "value", "value": "eu"})
            };
            let input = serde_json::from_value(json!({"source": source}))?;
            variables.insert(name.to_owned(), input);
        }
        api.put_environment_variables(api::EnvironmentVariablePutParams {
            environment_id: environment_id.clone(),
            variables,
            create_only: true,
        })
        .await?;
        let start = |command_id: &str, script: &str, more: Value| {
            let mut params = json!({
                "environmentId": environment_id,
                "commandId": command_id,
                "argv": ["/bin/sh", "-c", script],
                "waitMs": 20_000,
            });
            let more = more.as_object().unwrap().clone();
            params.as_object_mut().unwrap().extend(more);
            api.start_environment_command(serde_json::from_value(params).unwrap())
        };
        let lines = |command: &api::EnvironmentCommandView| -> Vec<String> {
            let chunks = &command.output.as_ref().expect("output").chunks;
            let bytes: Vec<u8> = chunks
                .iter()
                .flat_map(|chunk| BASE64.decode(&chunk.data_base64).unwrap())
                .collect();
            let text = String::from_utf8(bytes).unwrap();
            text.lines().map(str::to_owned).collect()
        };
        let names = "env | grep -E '^(LEDGER_PASSWORD|OTHER_SECRET|REGION)=' | cut -d= -f1 | sort";
        for (command_id, more, expected) in [
            (
                "all",
                json!({}),
                vec!["LEDGER_PASSWORD", "OTHER_SECRET", "REGION"],
            ),
            ("none", json!({"secrets": "none"}), vec!["REGION"]),
            (
                "one",
                json!({"secrets": ["LEDGER_PASSWORD"]}),
                vec!["LEDGER_PASSWORD", "REGION"],
            ),
        ] {
            let started = Instant::now();
            let command = start(command_id, names, more).await?.command;
            eprintln!("MEASURED one short command: {:?}", started.elapsed());
            assert_eq!(command.status, api::EnvironmentCommandStatusView::Exited);
            assert_eq!(lines(&command), expected);
        }

        // What the check has to say is that the password is gone.
        api.revoke_credential(serde_json::from_value(
            json!({"vault": vault, "credentialId": "ledger-password"}),
        )?)
        .await?;
        let command = start("gone", "exit 1", json!({"secrets": ["LEDGER_PASSWORD"]}))
            .await?
            .command;
        assert_eq!(command.missing_variables.len(), 1);
        assert_eq!(command.missing_variables[0].name, "LEDGER_PASSWORD");
        assert!(
            command.missing_variables[0].reason.contains("revoked"),
            "{command:?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal/PostgreSQL/MinIO; starts a registered environment daemon; run serially"]
async fn code_mode_runs_real_commands_and_agents() -> anyhow::Result<()> {
    scenario(true, commands_and_agents_case).await
}

async fn commands_and_agents_case(fixture: Fixture) -> anyhow::Result<()> {
    let environment = fixture
        .environment
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing daemon"))?;
    let child = fixture
        .api
        .create_profile(api::ProfileCreateParams {
            profile: api::AgentProfileInput {
                profile_id: api::ProfileId::new("code_child"),
                display_name: None,
                description: None,
                document: Default::default(),
            },
        })
        .await?
        .profile;
    let document = serde_json::from_value(json!({
        "environment":{"environmentId":environment,"directory":fixture.root},
        "environmentUse":{"access":"exec"},
        "agents":{"profiles":[child.profile_id],"maxDepth":2,"maxConcurrent":2,"runTimeoutMs":60000}
    }))?;
    let (model, scope) = fixture.run(document, r#"
            const [command, first] = await Promise.all([
                tools.exec_command({cmd:"printf joined-value > joined.txt; printf joined-value"}),
                tools.agent_start({profile:"code_child",input:"CHILD:first",label:"first child"})
            ]);
            const work = async promise =>
                (await tools.await({promises:[promise],mode:"all",timeout_ms:30000})).results[0].output;
            const agent = await work(first.promise);
            const [submitted, delegated] = await Promise.all([
                tools.exec_command({cmd:"sleep 1; cat joined.txt > submitted.txt; printf submitted-value",yield_time_ms:0}),
                tools.agent_start({profile:"code_child",input:"CHILD:delegated",label:"delegated child"})
            ]);
            const promises = [submitted.promise, delegated.promise];
            const waited = await tools.await({promises,mode:"all",timeout_ms:30000});
            const again = await tools.agent_assign({session_id:delegated.session_id,input:"CHILD:follow-up"});
            const followup = await work(again.promise);
            text({command,agent,waited});
            return {command,agent,submitted,delegated,waited,followup};
        "#).await?;
    let result = &model["return_value"];
    anyhow::ensure!(
        result["agent"]["status"] == "completed" && result["agent"]["output"] == "CHILD:first",
        "{model}"
    );
    let followup = &result["followup"];
    anyhow::ensure!(
        followup["status"] == "completed"
            && followup["output"] == "CHILD:follow-up"
            && followup["session_id"] == result["delegated"]["session_id"],
        "follow-up did not complete on the delegated child: {followup}"
    );
    anyhow::ensure!(
        result["command"]["status"] == "succeeded"
            && result["command"]["stdout"] == "joined-value"
            && result["command"]["promise"].is_null(),
        "a command that finishes in time is its own result: {model}"
    );
    anyhow::ensure!(result["submitted"]["status"] == "running", "{model}");
    let waited = result["waited"]["results"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing await results: {model}"))?;
    anyhow::ensure!(
        waited.len() == 2 && waited.iter().all(|value| value["status"] == "resolved"),
        "{model}"
    );
    let submitted = waited
        .iter()
        .find(|reply| reply["promise_id"] == result["submitted"]["promise"])
        .ok_or_else(|| anyhow::anyhow!("the command's promise was not resolved: {model}"))?;
    anyhow::ensure!(
        submitted["output"]["status"] == "succeeded"
            && submitted["output"]["exit_code"] == 0
            && submitted["output"]["stdout"] == "submitted-value",
        "{submitted}"
    );
    let child_reply = waited
        .iter()
        .find(|reply| reply["promise_id"] == result["delegated"]["promise"])
        .ok_or_else(|| anyhow::anyhow!("delegated child promise was not resolved: {model}"))?;
    let delegated: tools::agents::SubagentResultEnvelope =
        serde_json::from_value(child_reply["output"].clone())?;
    anyhow::ensure!(
        delegated.status == tools::agents::SubagentResultStatus::Completed
            && delegated.output.as_deref() == Some("CHILD:delegated"),
        "{delegated:?}"
    );
    anyhow::ensure!(
        std::fs::read(fixture.root.join("joined.txt"))? == b"joined-value"
            && std::fs::read(fixture.root.join("submitted.txt"))? == b"joined-value",
        "the commands must perform their dependent filesystem effects"
    );
    anyhow::ensure!(
        scope.calls.len() == 8
            && scope
                .calls
                .values()
                .all(|call| call.status == CodeToolCallOutcomeStatus::Succeeded),
        "{scope:?}"
    );
    let log = code_log::read_code_log(&fixture.store, &fixture.session).await?;
    let names: std::collections::BTreeSet<_> = log
        .calls_in(&scope.execution_id)
        .into_iter()
        .map(|call| call.tool_id.as_str())
        .collect();
    anyhow::ensure!(
        names
            == [
                "env.run_process",
                "agent.start",
                "agent.assign",
                "concurrency.await"
            ]
            .into_iter()
            .collect(),
        "{names:?}"
    );
    let children = fixture
        .api
        .list_sessions(api::SessionListParams {
            trees: vec![fixture.session.to_string()],
            subagent: Some(true),
            ..Default::default()
        })
        .await?
        .sessions;
    anyhow::ensure!(
        children.len() == 2,
        "expected real child sessions: {children:?}"
    );
    let child_ids: std::collections::BTreeSet<_> =
        children.iter().map(|child| child.id.as_str()).collect();
    let handles = [
        result["agent"]["session_id"].as_str().unwrap().to_owned(),
        delegated.session_id.clone(),
    ];
    let resolved = fixture
        .store
        .resolve_handles(store_pg::HandleKind::Session, &handles)
        .await?;
    anyhow::ensure!(
        child_ids == resolved.values().map(String::as_str).collect(),
        "replies must name the actual owned child sessions"
    );
    for child in children {
        let view = fixture
            .api
            .read_session(api::SessionReadParams {
                session_id: child.id,
                run_limit: None,
            })
            .await?
            .session;
        anyhow::ensure!(
            view.lifecycle_status == api::SessionLifecycleStatus::Open
                && view.activity == api::SessionActivity::Idle
                && view
                    .origin
                    .as_ref()
                    .is_some_and(|origin| origin.parent_session_id == fixture.session.as_str()),
            "child must be idle, open and owned by the parent: {}",
            view.id
        );
        let expected_runs = if view.id == resolved[&delegated.session_id] {
            2
        } else {
            1
        };
        anyhow::ensure!(
            view.runs.len() == expected_runs
                && view
                    .runs
                    .iter()
                    .all(|run| run.status == api::RunStatus::Completed),
            "unexpected assignments on {}: {:?}",
            view.id,
            view.runs
        );
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal/PostgreSQL/MinIO; starts a registered environment daemon; run serially"]
async fn code_mode_moves_files_between_the_machine_and_the_store() -> anyhow::Result<()> {
    scenario(true, files_case).await
}

async fn files_case(fixture: Fixture) -> anyhow::Result<()> {
    let environment = fixture
        .environment
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing daemon"))?;
    // More than one request carries, and far more than a script may hold.
    let content: Vec<u8> = (0..9 * 1024 * 1024 + 7)
        .map(|index: usize| (index % 251) as u8)
        .collect();
    std::fs::write(fixture.root.join("report.bin"), &content)?;
    let document = serde_json::from_value(json!({
        "environment":{"environmentId":environment,"directory":fixture.root},
        "environmentUse":{"access":"edit"}
    }))?;
    let (model, scope) = fixture
        .run(
            document,
            r#"
            const report = await tools.file_reference({path:"report.bin"});
            await tools.write_file({path:"archive/report.bin", content_ref:report});
            const list = await tools.blob_put({json:{files:[report.name]}, name:"list.json"});
            await tools.write_file({path:"archive/list.json", content_ref:list});
            const link = await file(report);
            return {report, link};
        "#,
        )
        .await?;
    let expected = harness::BlobRef::from_bytes(&content);
    let result = &model["return_value"];
    anyhow::ensure!(
        result["report"]["content_ref"] == expected.as_str()
            && result["report"]["byte_len"] == content.len()
            && result["link"]["content_ref"] == expected.as_str(),
        "{model}"
    );
    anyhow::ensure!(fixture.store.read_bytes(&expected).await? == content);
    anyhow::ensure!(
        std::fs::read(fixture.root.join("archive/report.bin"))? == content
            && std::fs::read(fixture.root.join("archive/list.json"))?
                == br#"{"files":["report.bin"]}"#,
        "both files must be on the machine"
    );
    anyhow::ensure!(
        scope.calls.len() == 5
            && scope
                .calls
                .values()
                .all(|call| call.status == CodeToolCallOutcomeStatus::Succeeded),
        "{scope:?}"
    );
    Ok(())
}
