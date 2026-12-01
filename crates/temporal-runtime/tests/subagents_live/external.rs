//! A later parent run reuses both the Lightspeed child and its ACP conversation.
use super::*;
use api::AgentApiService;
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
    if let Some(input) = brief.strip_prefix("START_ENV_REVIEW ") {
        if let Some(result) = outputs.first() {
            return model.final_result(request, result.clone()).await;
        }
        let pair = environment_reviewer(model, request).await?;
        return model
            .tool_calls_result(
                request,
                vec![(
                    AGENT_RUN_TOOL_NAME,
                    serde_json::json!({"environment_agent": pair, "input": input}),
                )],
            )
            .await;
    }
    if brief == "DELEGATE_ENV_HOLD" {
        let results: Vec<_> = request
            .request
            .context
            .entries
            .iter()
            .filter(|entry| {
                matches!(entry.source, harness::ContextEntrySource::Tool { run_id, .. } if run_id == request.run_id)
                    && matches!(entry.kind, ContextEntryKind::ToolResult { .. })
            })
            .collect();
        return match results.as_slice() {
            [] => {
                let pair = environment_reviewer(model, request).await?;
                model
                    .tool_calls_result(
                        request,
                        vec![(
                            AGENT_DELEGATE_TOOL_NAME,
                            serde_json::json!({"environment_agent": pair, "input": "HOLD_PROMPT"}),
                        )],
                    )
                    .await
            }
            [ack] => {
                let ack = model
                    .blobs
                    .read_text(&ack.content.content_ref)
                    .await
                    .map_err(io_error)?;
                let promise = super::parse_reply_promise(&ack)
                    .ok_or_else(|| io_error(format!("no promise: {ack}")))?;
                model
                    .tool_calls_result(
                        request,
                        vec![(
                            AWAIT_TOOL_NAME,
                            serde_json::json!({"promises": [promise], "mode": "all", "timeout_ms": 120_000}),
                        )],
                    )
                    .await
            }
            [_, awaited] => {
                let text = model
                    .blobs
                    .read_text(&awaited.content.content_ref)
                    .await
                    .map_err(io_error)?;
                model.final_result(request, text).await
            }
            _ => Err(io_error("unexpected extra tool call")),
        };
    }
    if let Some(child) = brief.strip_prefix("USE_CHILD ") {
        if let Some(result) = outputs.first() {
            return model.final_result(request, result.clone()).await;
        }
        return model
            .tool_calls_result(
                request,
                vec![(
                    AGENT_RUN_TOOL_NAME,
                    serde_json::json!({"child_session_id": child, "input": "Review again."}),
                )],
            )
            .await;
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

/// The environment reviewer the sub-agent catalog advertises.
async fn environment_reviewer(
    model: &SubagentScriptedLlm,
    request: &LlmGenerationRequest,
) -> Result<harness::SubagentExternalConfig, CoreAgentIoError> {
    let catalog = request
        .request
        .context
        .entries
        .iter()
        .rfind(|entry| {
            entry
                .key
                .as_ref()
                .is_some_and(|key| key.as_str() == tools::catalog::SUBAGENT_CATALOG_CONTEXT_KEY)
        })
        .ok_or_else(|| io_error("missing sub-agent catalog"))?;
    let menu = model
        .blobs
        .read_text(&catalog.content.content_ref)
        .await
        .map_err(io_error)?;
    let target = menu
        .lines()
        .find_map(|line| line.strip_prefix("- environment_agent: "))
        .ok_or_else(|| io_error(format!("missing environment reviewer in catalog: {menu}")))?;
    serde_json::from_str(target).map_err(io_error)
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and python3"]
async fn reviewer_restores_its_conversation_for_a_later_parent_run() -> anyhow::Result<()> {
    exercise_reviewer(None).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and python3"]
async fn force_closing_a_stopped_external_child_releases_the_awaiting_parent() -> anyhow::Result<()>
{
    reviewer_trial(None, Scenario::ForceCloseStoppedChild).await
}

enum Scenario {
    ReviewTwice,
    ForceCloseStoppedChild,
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and an authenticated LIGHTSPEED_TEST_ACP_ARGV; consumes two model turns"]
async fn parent_discovers_and_reuses_an_installed_environment_reviewer() -> anyhow::Result<()> {
    let argv = serde_json::from_str(&std::env::var("LIGHTSPEED_TEST_ACP_ARGV")?)?;
    exercise_reviewer(Some(argv)).await
}

async fn exercise_reviewer(installed: Option<Vec<String>>) -> anyhow::Result<()> {
    reviewer_trial(installed, Scenario::ReviewTwice).await
}

async fn reviewer_trial(installed: Option<Vec<String>>, scenario: Scenario) -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    require_storage_live_env()?;
    let dir = tempfile::Builder::new()
        .prefix("ls-sub-")
        .tempdir_in("/tmp")?;
    let cwd = dir.path().canonicalize()?;
    let state_dir = cwd.join("state");
    std::fs::create_dir(&state_dir)?;
    let credentialed = installed.is_some();
    let argv = installed.unwrap_or_else(|| {
        [
            "python3",
            "-u",
            "-c",
            include_str!("../fixtures/external_acp_reviewer.py"),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    });
    std::fs::write(
        state_dir.join("servers.json"),
        serde_json::to_vec(&serde_json::json!({
            "agentServers": {"reviewer": {
                "displayName": "Reviewer", "command": argv[0], "args": argv[1..]
            }}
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
        move |client, parent, api, _, sessions, model| async move {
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
                let mut features = subagents_features(&profile, 2);
                let grant = features.subagents.as_mut().unwrap();
                grant.allow_environment_agents = true;
                if credentialed {
                    grant.agents.clear();
                }
                features.environments = Some(api::EnvironmentsFeature {
                    version: api::CURRENT_FEATURE_VERSION,
                    selection: false,
                    prompts: None,
                    skills: None,
                    environments: vec![api::EnvironmentAttachment {
                        environment_id: Some(environment.clone()),
                        inherit: false,
                        default: false,
                        access: api::EnvironmentAccess::Exec,
                        working_directory: None,
                    }],
                });
                if let Scenario::ForceCloseStoppedChild = scenario {
                    return force_close_stopped_child(
                        &client,
                        &api,
                        &sessions,
                        &parent,
                        &model,
                        features,
                        &fixture_dir,
                    )
                    .await;
                }
                let child =
                    review_twice(&api, &sessions, &parent, &model, features, credentialed).await?;
                if !credentialed {
                    check_sibling_notes(&api, &sessions, &parent, &child, &profile, &fixture_dir)
                        .await?;
                }
                verify_detached_child(&api, &parent, &child).await?;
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

async fn review_twice(
    api: &Arc<GatewayAgentApi>,
    sessions: &Arc<dyn SessionStore>,
    parent: &SessionId,
    model: &ModelSelection,
    features: api::FeaturesConfig,
    credentialed: bool,
) -> anyhow::Result<SessionId> {
    let marker = uuid::Uuid::new_v4().simple().to_string();
    let (first_brief, expected_first, second_brief, expected_second) = if credentialed {
        (
            format!(
                "Review this finding: migration {marker} can lose rows during rollback. Remember the migration ID for our follow-up. Reply exactly REVIEWED and use no tools."
            ),
            "REVIEWED",
            "What was the migration ID in your previous review? Reply with exactly that ID. Use no tools.",
            marker.as_str(),
        )
    } else {
        (
            "CHILD_TASK 0".into(),
            "review recorded",
            "CHECK_PRIOR_REVIEW",
            "previous brief: CHILD_TASK 0",
        )
    };
    let first = start_subagent_parent_with_features(
        api,
        parent,
        model,
        features,
        &format!("START_ENV_REVIEW {first_brief}"),
    )
    .await?;
    let result = support::live::wait_for_terminal_run_with_timeout(
        api,
        parent,
        &first,
        Duration::from_secs(75),
    )
    .await?;
    anyhow::ensure!(
        final_assistant_text(&result)
            .unwrap_or_default()
            .contains(expected_first),
        "{result:?}"
    );
    let children = list_children(sessions, parent).await?;
    let [child] = children.as_slice() else {
        anyhow::bail!("expected one reviewer")
    };
    anyhow::ensure!(child.engine == harness::storage::SessionEngine::External);
    let first_child_run = api
        .read_session(SessionReadParams {
            session_id: child.session_id.to_string(),
            run_limit: Some(1),
        })
        .await?
        .session
        .runs
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing first child run"))?;
    let review = wait_for_terminal_run(api, &child.session_id, &first_child_run.id).await?;
    anyhow::ensure!(
        review.status == api::RunStatus::Completed
            && review.output_text.as_deref().map(str::trim) == Some(expected_first),
        "unexpected first child response: {:?} {:?}",
        review.status,
        review.output_text
    );
    // Wait for an observed retirement before requesting a second turn.
    if !credentialed {
        tokio::time::timeout(
            Duration::from_secs(100),
            support::live::wait_for_event(api.as_ref(), &child.session_id, |event| {
                matches!(
                    event,
                    api::SessionEventKindView::ExternalAgentDiagnostic {
                        diagnostic: api::ExternalAgentDiagnosticView::InstanceStopped,
                        ..
                    }
                )
            }),
        )
        .await??;
    }
    let second =
        support::live::start_text_run(api, parent, &format!("RECHECK_ENV_REVIEW {second_brief}"))
            .await?;
    let result = support::live::wait_for_terminal_run_with_timeout(
        api,
        parent,
        &second.id,
        Duration::from_secs(75),
    )
    .await?;
    anyhow::ensure!(
        final_assistant_text(&result)
            .unwrap_or_default()
            .contains(expected_second),
        "{result:?}"
    );
    let record = api
        .read_session(SessionReadParams {
            session_id: child.session_id.to_string(),
            run_limit: None,
        })
        .await?;
    anyhow::ensure!(
        record.session.runs.len() == 2 && list_children(sessions, parent).await?.len() == 1
    );
    let next = record
        .session
        .runs
        .iter()
        .find(|r| r.id != first_child_run.id)
        .ok_or_else(|| anyhow::anyhow!("missing second child run"))?;
    let recheck = wait_for_terminal_run(api, &child.session_id, &next.id).await?;
    anyhow::ensure!(
        recheck.status == api::RunStatus::Completed
            && recheck.output_text.as_deref().map(str::trim) == Some(expected_second),
        "unexpected follow-up child response: {:?} {:?}",
        recheck.status,
        recheck.output_text
    );
    Ok(child.session_id.clone())
}

/// The parent awaits an external child whose controller was terminated
/// mid-prompt. A forced close from the store cancels the child's run and
/// tells the parent's assignment, so the parent's await ends with it.
async fn force_close_stopped_child(
    client: &temporalio_client::Client,
    api: &Arc<GatewayAgentApi>,
    sessions: &Arc<dyn SessionStore>,
    parent: &SessionId,
    model: &ModelSelection,
    features: api::FeaturesConfig,
    fixture_dir: &std::path::Path,
) -> anyhow::Result<()> {
    let run =
        start_subagent_parent_with_features(api, parent, model, features, "DELEGATE_ENV_HOLD")
            .await?;
    support::live::wait_until(
        "the external child's prompt to be in flight",
        Duration::from_secs(45),
        async || Ok(fixture_dir.join("in-flight").exists()),
    )
    .await?;
    let children = list_children(sessions, parent).await?;
    let [child] = children.as_slice() else {
        anyhow::bail!("expected one external child, got {children:?}")
    };
    let child = child.session_id.clone();
    let child_run = api
        .read_session(SessionReadParams {
            session_id: child.to_string(),
            run_limit: None,
        })
        .await?
        .session
        .runs
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("the child has no run"))?;
    client
        .get_workflow_handle::<temporalio_client::UntypedWorkflow>(
            temporal_workflow::compose_workflow_id(support::live::live_universe_id()?, &child),
        )
        .terminate(
            temporalio_client::WorkflowTerminateOptions::builder()
                .reason("force close live test")
                .build(),
        )
        .await?;
    let closed = api
        .close_session(SessionCloseParams {
            session_id: child.to_string(),
            force: true,
        })
        .await?;
    anyhow::ensure!(closed.session.lifecycle_status == api::SessionLifecycleStatus::Closed);
    let cancelled = wait_for_terminal_run(api, &child, &child_run.id).await?;
    anyhow::ensure!(
        cancelled.status == api::RunStatus::Cancelled,
        "{cancelled:?}"
    );
    // The sub-agent supervisor's own liveness check is minutes away; only the
    // force close's terminal notification can end the await this soon.
    let answer = support::live::wait_for_terminal_run_with_timeout(
        api,
        parent,
        &run,
        Duration::from_secs(20),
    )
    .await?;
    anyhow::ensure!(answer.status == api::RunStatus::Completed, "{answer:?}");
    let awaited: serde_json::Value = serde_json::from_str(
        final_assistant_text(&answer).ok_or_else(|| anyhow::anyhow!("no answer: {answer:?}"))?,
    )?;
    let [result] = awaited["results"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    else {
        anyhow::bail!("unexpected await result: {awaited}")
    };
    anyhow::ensure!(
        awaited["outcome"] == "terminal"
            && result["status"] == "failed"
            && result["error"]["status"] == "cancelled"
            && result["error"]["session_id"] == child.as_str(),
        "unexpected await result: {awaited}"
    );
    Ok(())
}

async fn verify_detached_child(
    api: &GatewayAgentApi,
    parent: &SessionId,
    child: &SessionId,
) -> anyhow::Result<()> {
    let read = |id: &SessionId| {
        api.read_session(SessionReadParams {
            session_id: id.to_string(),
            run_limit: None,
        })
    };
    let runs_before = read(child).await?.session.runs.len();
    let prior = read(parent).await?.session;
    let mut config = prior
        .config
        .and_then(api::SessionConfigDocument::into_core)
        .unwrap();
    config.features.as_mut().unwrap().environments = None;
    api.put_session_config(api::SessionConfigPutParams {
        session_id: parent.to_string(),
        config: config.into(),
        expected_config_revision: Some(prior.config_revision),
    })
    .await?;
    let denied = support::live::start_text_run(api, parent, &format!("USE_CHILD {child}")).await?;
    let denied = wait_for_terminal_run(api, parent, &denied.id).await?;
    anyhow::ensure!(
        denied
            .tool_batches
            .iter()
            .flat_map(|batch| &batch.calls)
            .any(|call| call.tool_name == AGENT_RUN_TOOL_NAME
                && call.status == api::ToolItemStatus::Failed),
        "expected a rejected follow-up after detaching the environment: {denied:?}"
    );
    assert_eq!(read(child).await?.session.runs.len(), runs_before);
    Ok(())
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
