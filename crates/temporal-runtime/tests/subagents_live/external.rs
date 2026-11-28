//! A later parent run reuses both the Lightspeed child and its ACP conversation.
use super::*;
use environment_daemon::{
    DaemonRuntime,
    config::{DaemonConfig, ListenAddr},
};
use temporal_runtime::{
    environments::gateway::EnvironmentGatewayClientConfig,
    gateway::{DEFAULT_MAX_REQUEST_BODY_BYTES, GatewayRoutes, GatewayState, gateway_router},
};

const SIBLING_NOTE: &str = "Check rollback with an empty table.";

pub(super) async fn generate_peer_exchange(
    model: &SubagentScriptedLlm,
    request: &LlmGenerationRequest,
    brief: &str,
) -> Result<LlmGenerationResult, CoreAgentIoError> {
    let mut outputs = Vec::new();
    for entry in &request.request.context.entries {
        if matches!(entry.source, harness::ContextEntrySource::Tool { run_id, .. } if run_id == request.run_id)
            && matches!(entry.kind, ContextEntryKind::ToolResult { .. })
        {
            outputs.push(
                model
                    .blobs
                    .read_text(&entry.content.content_ref)
                    .await
                    .map_err(io_error)?,
            );
        }
    }
    if let Some(args) = brief.strip_prefix("BRIEF_SIBLING ") {
        let (agent, tester) = args
            .split_once(' ')
            .ok_or_else(|| io_error("missing tester"))?;
        if let Some(result) = outputs.first() {
            return model.final_result(request, result.clone()).await;
        }
        return model
            .tool_calls_result(
                request,
                vec![(
                    AGENT_RUN_TOOL_NAME,
                    serde_json::json!({
                        "agent": agent, "input": format!("MESSAGE_TESTER {tester}")
                    }),
                )],
            )
            .await;
    }
    let tester = brief.strip_prefix("MESSAGE_TESTER ").unwrap();
    match outputs.as_slice() {
        [] => {
            model
                .tool_calls_result(request, vec![("agent_list", serde_json::json!({}))])
                .await
        }
        [directory] if directory.contains(tester) => {
            model
                .tool_calls_result(
                    request,
                    vec![(
                        "agent_message",
                        serde_json::json!({"to":tester,"text":SIBLING_NOTE}),
                    )],
                )
                .await
        }
        [_, receipt] => model.final_result(request, receipt.clone()).await,
        _ => Err(io_error(format!(
            "leaf failed to discover its external sibling: {outputs:?}"
        ))),
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and python3"]
async fn reviewer_restores_its_conversation_for_a_later_parent_run() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    require_storage_live_env()?;
    let dir = tempfile::Builder::new()
        .prefix("ls-sub-")
        .tempdir_in("/tmp")?;
    let cwd = dir.path().canonicalize()?;
    let state_dir = cwd.join("state");
    std::fs::create_dir(&state_dir)?;
    std::fs::write(
        state_dir.join("agents.json"),
        serde_json::to_vec(&serde_json::json!({
            "agents": [{"agentId":"reviewer","displayName":"Reviewer","driver":"acp",
                          "argv":["python3","-u","-c",include_str!("../fixtures/external_acp_reviewer.py")]}]
        }))?,
    )?;
    let socket = cwd.join("daemon.sock");
    let fixture_dir = cwd.clone();
    let daemon = DaemonRuntime::new(DaemonConfig {
        listen: Some(ListenAddr::Unix(socket.clone())),
        cwd: cwd.clone(),
        fs_root: cwd,
        state_dir,
        read_only_fs: false,
        registration: None,
        scrubbed_env: std::env::vars_os()
            .filter_map(|(name, _)| name.into_string().ok())
            .filter(|name| name.starts_with("LIGHTSPEED_"))
            .collect(),
    })?;
    let shutdown = daemon.shutdown().clone();
    let envd = tokio::spawn(environment_daemon::server::run(daemon));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut gateway = EnvironmentGatewayClientConfig::new(
        format!("http://{}", listener.local_addr()?),
        uuid::Uuid::new_v4().to_string(),
    );
    gateway.allow_external_environments = true;
    let result = run_with_subagent_gateway(
        SubagentWaitPolicy::default(),
        Some(gateway),
        None,
        Duration::from_secs(300),
        move |_client, parent, api, _, sessions, model| async move {
            let router = gateway_router(
                Arc::new(GatewayState::for_api(api.clone())),
                DEFAULT_MAX_REQUEST_BODY_BYTES,
                GatewayRoutes::ALL,
            );
            let route = tokio::spawn(async move { axum::serve(listener, router).await });
            let environment = api
                .create_external_environment(api::EnvironmentExternalCreateParams {
                    environment_id: None,
                    request_id: format!("env-{parent}"),
                    endpoint: format!("unix://{}", socket.display()),
                    display_name: None,
                    metadata: Default::default(),
                })
                .await?
                .environment
                .environment_id;
            let profile = create_child_profile(&api).await?;
            let scenario = async {
                let name = ProfileId::try_new("reviewer".to_owned())?;
                let mut features = subagents_features(&profile, 2);
                let grant = features.subagents.as_mut().unwrap();
                grant.external_agents = vec![api::SubagentExternalGrant {
                    name,
                    environment_id: environment.clone(),
                    agent_id: "reviewer".into(),
                }];
                let first = start_subagent_parent_with_features(
                    &api,
                    &parent,
                    &model,
                    features,
                    "AGENT_RUN reviewer",
                )
                .await?;
                let result = support::live::wait_for_terminal_run_with_timeout(
                    &api,
                    &parent,
                    &first,
                    Duration::from_secs(75),
                )
                .await?;
                anyhow::ensure!(
                    final_assistant_text(&result)
                        .unwrap_or_default()
                        .contains("review recorded"),
                    "{result:?}"
                );
                let children = list_children(&sessions, &parent).await?;
                let [child] = children.as_slice() else {
                    anyhow::bail!("expected one reviewer")
                };
                anyhow::ensure!(child.engine == harness::storage::SessionEngine::External);
                // Wait for an observed retirement before requesting a second turn.
                tokio::time::timeout(
                    Duration::from_secs(100),
                    support::live::wait_for_event(api.as_ref(), &child.session_id, |event| {
                        matches!(
                            event,
                            api::SessionEventKindView::ExternalInstanceStopped { .. }
                        )
                    }),
                )
                .await??;
                let second =
                    support::live::start_text_run(&api, &parent, "RECHECK_PREVIOUS_REVIEWER")
                        .await?;
                let result = support::live::wait_for_terminal_run_with_timeout(
                    &api,
                    &parent,
                    &second.id,
                    Duration::from_secs(75),
                )
                .await?;
                anyhow::ensure!(
                    final_assistant_text(&result)
                        .unwrap_or_default()
                        .contains("previous brief: CHILD_TASK 0"),
                    "{result:?}"
                );
                let record = api
                    .read_session(SessionReadParams {
                        session_id: child.session_id.to_string(),
                        run_limit: None,
                    })
                    .await?;
                anyhow::ensure!(
                    record.session.runs.len() == 2
                        && list_children(&sessions, &parent).await?.len() == 1
                );
                check_sibling_notes(
                    &api,
                    &sessions,
                    &parent,
                    &child.session_id,
                    &profile,
                    &fixture_dir,
                )
                .await?;
                anyhow::Ok(())
            }
            .await;
            let closed = api
                .close_session(SessionCloseParams {
                    session_id: parent.to_string(),
                    force: true,
                })
                .await;
            let retired = api
                .close_environment(api::EnvironmentCloseParams {
                    environment_id: environment,
                })
                .await;
            let _ = api
                .delete_profile(ProfileDeleteParams {
                    profile_id: profile,
                })
                .await;
            route.abort();
            scenario?;
            closed?;
            retired?;
            Ok(())
        },
    )
    .await;
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(10), envd).await??;
    result
}

async fn check_sibling_notes(
    api: &Arc<GatewayAgentApi>,
    sessions: &Arc<dyn SessionStore>,
    parent: &SessionId,
    child: &SessionId,
    profile: &ProfileId,
    fixture_dir: &std::path::Path,
) -> anyhow::Result<()> {
    use temporal_runtime::subagents::SubagentChildRuntime;
    let runtime = AgentApiSubagentRuntime::new(api.clone());
    let during = support::live::start_text_run(api, child, "HOLD_PROMPT").await?;
    support::live::wait_until(
        "external prompt in flight",
        Duration::from_secs(30),
        async || Ok(fixture_dir.join("in-flight").exists()),
    )
    .await?;
    let sender_run =
        support::live::start_text_run(api, parent, &format!("BRIEF_SIBLING {profile} {child}"))
            .await?;
    let receipt = wait_for_terminal_run(api, parent, &sender_run.id).await?;
    std::fs::write(fixture_dir.join("release-prompt"), "")?;
    anyhow::ensure!(
        final_assistant_text(&receipt)
            .is_some_and(|t| t.contains("next explicitly started prompt")),
        "{receipt:?}"
    );
    let finished = wait_for_terminal_run(api, child, &during.id).await?;
    anyhow::ensure!(finished.status == api::RunStatus::Completed);

    let siblings = list_children(sessions, parent).await?;
    let sender = siblings
        .iter()
        .find(|s| s.engine == harness::storage::SessionEngine::Core)
        .ok_or_else(|| anyhow::anyhow!("native sibling missing"))?;
    let call = receipts::call(&sender.session_id, "idle-note");
    let deliver = |text| runtime.send_message(&call, child.as_str(), text);
    let (original, retry) = tokio::try_join!(
        deliver("Also check the index."),
        deliver("Also check the index.")
    )?;
    assert_eq!(original, retry);
    assert_eq!(
        original.delivery,
        tools::agent_message::AgentMessageDelivery::NextPrompt
    );
    assert_eq!(
        deliver("Different text").await.unwrap_err().kind,
        api::AgentApiErrorKind::Conflict
    );

    let outgoing = runtime
        .send_message(&receipts::call(child, "outgoing"), "parent", "No")
        .await
        .unwrap_err();
    assert_eq!(
        outgoing.kind,
        api::AgentApiErrorKind::SessionCapabilityUnavailable
    );
    for expect_notes in [true, false] {
        let read = support::live::start_text_run(api, child, "READ_SIBLING_NOTES").await?;
        let finished = wait_for_terminal_run(api, child, &read.id).await?;
        let text = finished.output_text.as_deref().unwrap_or_default();
        for note in [SIBLING_NOTE, "Also check the index."] {
            assert_eq!(
                text.matches(note).count(),
                usize::from(expect_notes),
                "{text}"
            );
        }
        if expect_notes {
            assert!(text.contains(sender.session_id.as_str()), "{text}");
        }
    }
    let record = api
        .read_session(SessionReadParams {
            session_id: child.to_string(),
            run_limit: None,
        })
        .await?;
    assert_eq!(
        record.session.runs.len(),
        5,
        "a passive note started an extra run"
    );
    Ok(())
}
