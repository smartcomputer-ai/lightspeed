//! External sessions through the gateway, real Temporal worker, Postgres and
//! envd. Each credentialed trial consumes two turns with an operator's ACP agent.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/follow.rs"]
mod follow;
#[path = "external_sessions_live/interactions.rs"]
mod interactions;
#[path = "external_sessions_live/process_loss.rs"]
mod process_loss;
#[path = "external_sessions_live/queued_steering.rs"]
mod queued_steering;
#[path = "external_sessions_live/reconnect.rs"]
mod reconnect;
#[path = "external_sessions_live/restart.rs"]
mod restart;
#[path = "external_sessions_live/settings.rs"]
mod settings;
mod support;
#[path = "external_sessions_live/worker_restart.rs"]
mod worker_restart;
#[path = "external_sessions_live/workspaces.rs"]
mod workspaces;

use anyhow::{Context, ensure};
use api::{AgentApiService, SessionEventKindView};
use environment_daemon::{
    DaemonRuntime,
    config::{DaemonConfig, ListenAddr},
};
use harness::SessionId;
use serde_json::json;
use std::{collections::BTreeMap, fs, path::PathBuf, sync::Arc, time::Duration};
use support::live::*;
use temporal_runtime::{
    environments::gateway::EnvironmentGatewayClientConfig,
    gateway::{
        DEFAULT_MAX_REQUEST_BODY_BYTES, GatewayAgentApi, GatewayRoutes, GatewayState,
        gateway_router,
    },
    pg_store_from_env,
    worker::{SessionTools, WorkerActivities},
};

enum Trial {
    Normal,
    IdleRetirement,
    Disconnect,
    Restart(worker_restart::Restart),
}

struct TrialContext {
    api: Arc<GatewayAgentApi>,
    client: temporalio_client::Client,
    id: SessionId,
    work: PathBuf,
    environment: String,
    follow_url: String,
    link: Option<reconnect::Link>,
    daemon: DaemonRuntime,
    gateway: EnvironmentGatewayClientConfig,
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and an authenticated LIGHTSPEED_TEST_ACP_ARGV; consumes two model turns"]
async fn two_turns_use_the_same_external_conversation() -> anyhow::Result<()> {
    trial(installed_agent()?, Trial::Normal, async |ctx| {
        continue_conversation(&ctx.api, &ctx.id, false).await
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and a resumable authenticated LIGHTSPEED_TEST_ACP_ARGV; consumes two model turns"]
async fn a_new_process_loads_the_same_external_conversation() -> anyhow::Result<()> {
    trial(installed_agent()?, Trial::IdleRetirement, async |ctx| {
        continue_conversation(&ctx.api, &ctx.id, true).await
    })
    .await
}

fn recovery_peer(mode: &str) -> Vec<String> {
    [
        "python3",
        "-u",
        "-c",
        include_str!("fixtures/external_acp_recovery.py"),
        mode,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn installed_agent() -> anyhow::Result<Vec<String>> {
    Ok(serde_json::from_str(
        &std::env::var("LIGHTSPEED_TEST_ACP_ARGV")
            .context("set LIGHTSPEED_TEST_ACP_ARGV to the installed harness launch argv")?,
    )?)
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn permission_decisions_and_cancellation_reach_the_harness() -> anyhow::Result<()> {
    trial(
        vec![
            "python3".into(),
            "-u".into(),
            "-c".into(),
            include_str!("fixtures/external_acp_permissions.py").into(),
        ],
        Trial::Normal,
        async |ctx| {
            decide_or_cancel(
                &ctx.api,
                &ctx.id,
                &ctx.follow_url,
                &ctx.work.join("release-draft"),
            )
            .await
        },
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn external_identity_updates_at_queued_prompt_start() -> anyhow::Result<()> {
    trial(recovery_peer("identity"), Trial::Normal, async |ctx| {
        let api = ctx.api.as_ref();
        let id = &ctx.id;
        let first = start_text_run(api, id, "first").await?;
        let log = ctx.work.join("prompts");
        wait_until("first prompt", Duration::from_secs(25), async || {
            Ok(log.exists())
        })
        .await?;
        let queued = start_text_run(api, id, "second").await?;
        api.rename_session(api::SessionRenameParams {
            session_id: id.to_string(),
            display_name: Some("Rollback review".into()),
        })
        .await?;
        fs::write(ctx.work.join("release"), "")?;
        wait_for_terminal_run(api, id, &first.id).await?;
        wait_for_terminal_run(api, id, &queued.id).await?;
        let third = start_text_run(api, id, "third").await?;
        wait_for_terminal_run(api, id, &third.id).await?;

        let prompts = fs::read_to_string(log)?
            .lines()
            .map(serde_json::from_str::<Vec<String>>)
            .collect::<Result<Vec<_>, _>>()?;
        let [first, second, third] = prompts.as_slice() else {
            anyhow::bail!("unexpected prompts: {prompts:?}");
        };
        let [first_input, original] = first.as_slice() else {
            anyhow::bail!("{first:?}")
        };
        let [second_input, updated] = second.as_slice() else {
            anyhow::bail!("{second:?}")
        };
        ensure!(first_input == "first" && second_input == "second");
        let handle = pg_store_from_env()
            .await?
            .resource_handle(store_pg::HandleKind::Session, id.as_str())
            .await?;
        let address = format!("Session ID: \"{handle}\"");
        ensure!(original.contains(&address) && original.contains("Visibility:"));
        ensure!(!original.contains("Rollback review"));
        ensure!(updated.contains(&address) && updated.contains("Rollback review"));
        ensure!(third.as_slice() == ["third"]);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn external_steering_reaches_the_active_prompt_once() -> anyhow::Result<()> {
    trial(recovery_peer("steering"), Trial::Normal, async |ctx| {
        let api = ctx.api.as_ref();
        let id = &ctx.id;
        let run = start_text_run(api, id, "wait for my instruction").await?;
        wait_until(
            "the ACP prompt to start",
            Duration::from_secs(25),
            async || Ok(ctx.work.join("awaiting-steer").exists()),
        )
        .await?;
        let instruction = "finish with the unit test";
        let steer = api::RunSteerParams {
            queued_run_id: None,
            enqueue_if_finished: false,
            session_id: id.to_string(),
            run_id: run.id.clone(),
            submission_id: Some("steer-once".into()),
            items: vec![api::InputItem::Text {
                text: instruction.into(),
                origin: None,
                provenance_ref: None,
            }],
        };
        let (receipt, retry) =
            tokio::try_join!(api.steer_run(steer.clone()), api.steer_run(steer.clone()))?;
        ensure!(retry.steering_id == receipt.steering_id);
        let terminal = wait_for_terminal_run(api, id, &run.id).await?;
        ensure!(terminal.status == api::RunStatus::Completed, "{terminal:?}");
        let answer = format!("Received {instruction}");
        ensure!(terminal.output_text.as_deref() == Some(answer.as_str()));
        ensure!(receipt.steering_id.is_some());
        let replay = api
            .steer_run(api::RunSteerParams {
                enqueue_if_finished: true,
                ..steer.clone()
            })
            .await?;
        ensure!(replay.steering_id == receipt.steering_id && replay.run.id == run.id);
        ensure!(fs::read_to_string(ctx.work.join("effects"))? == format!("{instruction}\n"));
        let events = history(api, id).await?;
        let transcript: Vec<_> = events
            .iter()
            .filter(|event| event.joins.run_id.as_ref() == Some(&run.id))
            .filter_map(|event| match &event.kind {
                SessionEventKindView::ExternalEntriesCommitted { .. } => agent_entries(event)
                    .find(|entry| is_assistant(entry))
                    .and_then(|entry| entry.text.as_deref()),
                SessionEventKindView::RunSteeringAccepted {
                    steering_id, input, ..
                } => {
                    assert_eq!(Some(steering_id), receipt.steering_id.as_ref());
                    let [entry] = input.as_slice() else {
                        panic!("unexpected steering input: {input:?}")
                    };
                    entry.preview.as_deref()
                }
                _ => None,
            })
            .collect();
        assert_eq!(transcript, ["Working.", instruction, answer.as_str()]);

        let start = |params: &api::RunSteerParams| api::RunStartParams {
            session_id: params.session_id.clone(),
            source: api::RunStartSource::Input {
                items: params.items.clone(),
            },
            submission_id: params.submission_id.clone(),
            config: None,
            notify_on_terminal: None,
        };
        ensure!(
            api.start_run(start(&steer)).await.unwrap_err().kind
                == api::AgentApiErrorKind::Rejected
        );
        let mut fallback = api::RunSteerParams {
            submission_id: Some("missed-turn".into()),
            items: vec![api::InputItem::Text {
                text: "recall".into(),
                origin: None,
                provenance_ref: None,
            }],
            ..steer
        };
        ensure!(
            api.steer_run(fallback.clone()).await.unwrap_err().kind
                == api::AgentApiErrorKind::Rejected
        );
        fallback.enqueue_if_finished = true;
        let (first, retry) = tokio::try_join!(
            api.steer_run(fallback.clone()),
            api.steer_run(fallback.clone())
        )?;
        ensure!(first.steering_id.is_none() && retry.steering_id.is_none());
        ensure!(first.run.id == retry.run.id && first.run.id != run.id);
        wait_for_terminal_run(api, id, &first.run.id).await?;
        ensure!(api.steer_run(fallback.clone()).await?.run.id == first.run.id);
        ensure!(
            api.start_run(start(&fallback)).await.unwrap_err().kind
                == api::AgentApiErrorKind::Rejected
        );
        fallback.run_id = first.run.id;
        ensure!(
            api.steer_run(fallback.clone()).await.unwrap_err().kind
                == api::AgentApiErrorKind::Rejected
        );
        fallback.submission_id = Some("ordinary".into());
        api.start_run(start(&fallback)).await?;
        ensure!(
            api.steer_run(fallback).await.unwrap_err().kind == api::AgentApiErrorKind::Rejected
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn external_steering_never_requeues_an_unacknowledged_dispatch() -> anyhow::Result<()> {
    trial(recovery_peer("steering"), Trial::Normal, async |ctx| {
        let api = ctx.api.as_ref();
        let run = start_text_run(api, &ctx.id, "wait for my instruction").await?;
        wait_until(
            "the ACP prompt to start",
            Duration::from_secs(25),
            async || Ok(ctx.work.join("awaiting-steer").exists()),
        )
        .await?;
        let steer = api::RunSteerParams {
            queued_run_id: None,
            enqueue_if_finished: true,
            session_id: ctx.id.to_string(),
            run_id: run.id.clone(),
            submission_id: Some("unknown-delivery".into()),
            items: vec![api::InputItem::Text {
                text: "lose the acknowledgement".into(),
                origin: None,
                provenance_ref: None,
            }],
        };
        let error = api.steer_run(steer.clone()).await.unwrap_err();
        ensure!(
            error.kind == api::AgentApiErrorKind::OperationPending,
            "{error:?}"
        );
        ensure!(error.submission_id == steer.submission_id);
        wait_for_terminal_run(api, &ctx.id, &run.id).await?;
        let retry = api.steer_run(steer).await.unwrap_err();
        ensure!(
            retry.kind == api::AgentApiErrorKind::OperationPending,
            "{retry:?}"
        );
        ensure!(fs::read_to_string(ctx.work.join("effects"))? == "lose the acknowledgement\n");
        ensure!(
            history(api, &ctx.id)
                .await?
                .iter()
                .filter(|event| matches!(&event.kind, SessionEventKindView::RunAccepted { .. }))
                .count()
                == 1
        );
        Ok(())
    })
    .await
}

async fn trial(
    argv: Vec<String>,
    scenario: Trial,
    exercise: impl AsyncFnOnce(&TrialContext) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    trial_with_options(argv, scenario, Default::default(), exercise).await
}

async fn trial_with_options(
    argv: Vec<String>,
    scenario: Trial,
    options: BTreeMap<String, api::ExternalOptionValue>,
    exercise: impl AsyncFnOnce(&TrialContext) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let temp = tempfile::Builder::new()
        .prefix("ls-ext-")
        .tempdir_in("/tmp")?;
    let base = temp.path().canonicalize()?;
    let work = base.join("work");
    let state_dir = base.join("state");
    fs::create_dir(&work)?;
    fs::create_dir(&state_dir)?;
    fs::write(
        state_dir.join("servers.json"),
        serde_json::to_vec(&json!({
            "agentServers": {"live": {
                "displayName": "Live harness", "command": argv[0], "args": argv[1..]
            }}
        }))?,
    )?;
    let socket = base.join("envd.sock");
    // This in-process envd shares the worker's process environment. Omit
    // gateway, database and test settings when spawning the external agent.
    let scrubbed_env = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| name.starts_with("LIGHTSPEED_"))
        .collect();
    let daemon = DaemonRuntime::new(DaemonConfig {
        listen: Some(ListenAddr::Unix(socket.clone())),
        cwd: work.clone(),
        fs_root: work.clone(),
        state_dir,
        read_only_fs: false,
        registration: None,
        scrubbed_env,
    })?;
    let shutdown = daemon.shutdown().clone();
    let envd = tokio::spawn(environment_daemon::server::run(daemon.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let mut gateway =
        EnvironmentGatewayClientConfig::new(base_url.clone(), uuid::Uuid::new_v4().to_string());
    gateway.allow_external_environments = true;
    let (endpoint, link) = if matches!(scenario, Trial::Disconnect) {
        let path = base.join("proxy.sock");
        let link = reconnect::proxy(&path, socket.clone())?;
        (path, Some(link))
    } else {
        (socket.clone(), None)
    };
    let worker_gateway = gateway.clone();
    let run_client = move |client: temporalio_client::Client, queue, id: SessionId| async move {
        let api = Arc::new(
            GatewayAgentApi::builder(client.clone(), pg_store_from_env().await?)
                .with_task_queue(queue)
                .with_environment_gateway(gateway.clone())
                .build(),
        );
        let router = gateway_router(
            Arc::new(GatewayState::for_api(api.clone())),
            DEFAULT_MAX_REQUEST_BODY_BYTES,
            GatewayRoutes::ALL,
        );
        let route = tokio::spawn(async move { axum::serve(listener, router).await });
        let environment = api
            .create_external_environment(api::EnvironmentExternalCreateParams {
                request_id: format!("create-{id}"),
                environment_id: None,
                endpoint: format!("unix://{}", endpoint.display()),
                display_name: None,
                metadata: Default::default(),
            })
            .await?
            .environment
            .environment_id;
        let catalog_url = format!(
            "{base_url}/api/v1/universes/{}/environments/{environment}/agents",
            live_universe_id()?
        );
        let follow_url = format!(
            "{base_url}/api/v1/universes/{}/sessions/{id}/follow",
            live_universe_id()?
        );
        let ctx = TrialContext {
            api,
            client,
            id,
            work,
            environment,
            follow_url,
            link,
            daemon,
            gateway,
        };
        let result = async {
            open_session(&ctx, &catalog_url, options).await?;
            exercise(&ctx).await
        }
        .await;
        let closed = ctx
            .api
            .close_session(api::SessionCloseParams {
                session_id: ctx.id.to_string(),
                force: true,
            })
            .await;
        let retired = ctx
            .api
            .close_environment(api::EnvironmentCloseParams {
                environment_id: ctx.environment,
            })
            .await;
        route.abort();
        result?;
        // A scenario may have deleted its session.
        if let Err(error) = closed
            && error.kind != api::AgentApiErrorKind::NotFound
        {
            return Err(error.into());
        }
        retired?;
        Ok(())
    };
    let result = match scenario {
        Trial::Restart(restart) => {
            worker_restart::run_workers(worker_gateway, restart, run_client).await
        }
        _ => {
            let hosted = SessionTools::from_pg_store(pg_store_from_env().await?)
                .with_environment_gateway(worker_gateway.clone());
            let activities = WorkerActivities::for_universe(
                live_universe_id()?,
                fake_activity_state()
                    .await?
                    .with_hosted_tools(Arc::new(hosted))
                    .with_environment_gateway(worker_gateway),
            );
            // The restoration trial also waits out the real idle timer between model turns.
            let budget = if matches!(scenario, Trial::IdleRetirement) {
                LIVE_TEST_BUDGET + Duration::from_secs(100)
            } else {
                LIVE_TEST_BUDGET
            };
            run_with_live_worker_timeout(budget, activities, run_client).await
        }
    };
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(10), envd).await??;
    result
}

/// Starts the advertised agent in the root directory of the machine.
fn start_params(ctx: &TrialContext, id: &SessionId) -> api::ExternalSessionStartParams {
    api::ExternalSessionStartParams {
        session_id: Some(id.to_string()),
        display_name: None,
        metadata: Default::default(),
        delete_after_close_ms: None,
        access: None,
        environment_id: ctx.environment.clone(),
        agent_id: "live".to_owned(),
        directory: None,
        options: Default::default(),
    }
}

async fn open_session(
    ctx: &TrialContext,
    catalog_url: &str,
    options: BTreeMap<String, api::ExternalOptionValue>,
) -> anyhow::Result<()> {
    let api = ctx.api.as_ref();
    let id = &ctx.id;
    let catalog = reqwest::get(catalog_url)
        .await?
        .error_for_status()?
        .json::<api::EnvironmentAgentListResponse>()
        .await?;
    let [agent] = catalog.agents.as_slice() else {
        anyhow::bail!("unexpected advertised agents: {:?}", catalog.agents)
    };
    ensure!(
        agent.agent_id == "live" && agent.display_name == "Live harness" && agent.driver == "acp",
        "unexpected advertised agent: {agent:?}"
    );
    ensure!(
        ctx.daemon.idle_report().await.running_server_count == 0,
        "agent discovery started a harness"
    );
    let params = api::ExternalSessionStartParams {
        options,
        ..start_params(ctx, id)
    };
    api.start_external_session(params.clone()).await?;
    api.start_external_session(params).await?;
    let view = read_session_view(api, id).await?;
    ensure!(
        view.external.as_ref().is_some_and(|external| {
            external.agent_id == agent.agent_id
                && external.directory.as_deref().map(std::path::Path::new)
                    == Some(ctx.work.as_path())
                && external.environment_id == ctx.environment
        }),
        "session/read did not identify the external agent and environment: {view:?}"
    );
    Ok(())
}

async fn continue_conversation(
    api: &GatewayAgentApi,
    id: &SessionId,
    wait_for_retirement: bool,
) -> anyhow::Result<()> {
    let token = format!("LIGHTSPEED_{}", uuid::Uuid::new_v4().simple());
    let first = format!(
        "Remember the identifier {token} for my next question. Respond with exactly READY. Use no tools."
    );
    let mut completed = Vec::new();
    for (input, expected) in [
        (first.as_str(), "READY"),
        (
            "What identifier did I ask you to remember? Reply with exactly the identifier and use no tools.",
            token.as_str(),
        ),
    ] {
        let submission = api::RunStartParams {
            session_id: id.to_string(),
            submission_id: Some(format!("turn-{}", completed.len() + 1)),
            source: api::RunStartSource::Input {
                items: vec![api::InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: input.to_owned(),
                }],
            },
            config: None,
            notify_on_terminal: None,
        };
        let started = api.start_run(submission.clone()).await?.run;
        let run = wait_for_terminal_run_with_timeout(api, id, &started.id, Duration::from_secs(75))
            .await?;
        ensure!(
            run.status == api::RunStatus::Completed,
            "external run {}: {:?} {:?}",
            run.id,
            run.status,
            run.failure
        );
        ensure!(
            run.output_text.as_deref().map(str::trim) == Some(expected),
            "run {} returned unexpected terminal text {:?}",
            started.id,
            run.output_text
        );
        if wait_for_retirement && completed.is_empty() {
            let events = history(api, id).await?;
            ensure!(
                events.iter().any(|e| matches!(
                    e.kind,
                    SessionEventKindView::ExternalAgentDiagnostic {
                        diagnostic: api::ExternalAgentDiagnosticView::CapabilitiesNegotiated {
                            load_session: true,
                            ..
                        },
                        ..
                    }
                )),
                "installed adapter did not advertise session/load"
            );
            tokio::time::timeout(
                Duration::from_secs(100),
                wait_for_event(api, id, |event| {
                    matches!(
                        event,
                        SessionEventKindView::ExternalAgentDiagnostic {
                            diagnostic: api::ExternalAgentDiagnosticView::InstanceStopped,
                            ..
                        }
                    )
                }),
            )
            .await
            .context("agent did not retire after its idle grace")??;
        }
        completed.push((submission, started.id, expected));
    }
    let before = history(api, id).await?;
    let (first, first_id, _) = &completed[0];
    let replay = api.start_run(first.clone()).await?.run;
    ensure!(
        replay.id == *first_id && replay.status == api::RunStatus::Completed,
        "replaying the first submission did not return the original completed run"
    );
    let events = history(api, id).await?;
    let dispatches = |events: &[api::SessionEventView]| {
        events
            .iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    SessionEventKindView::ExternalAgentDiagnostic {
                        diagnostic: api::ExternalAgentDiagnosticView::CommandDispatched { .. },
                        ..
                    }
                )
            })
            .count()
    };
    ensure!(
        dispatches(&events) == dispatches(&before),
        "replaying a submission dispatched an extra command"
    );
    ensure!(
        events
            .iter()
            .filter(|event| matches!(event.kind, SessionEventKindView::RunAccepted { .. }))
            .count()
            == 2,
        "expected exactly two accepted runs"
    );
    let bindings: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            SessionEventKindView::ExternalAgentDiagnostic {
                instance_id,
                diagnostic:
                    api::ExternalAgentDiagnosticView::ConversationBound {
                        conversation_id,
                        restored,
                    },
            } => Some((instance_id, conversation_id, *restored)),
            _ => None,
        })
        .collect();
    if wait_for_retirement {
        let [first, second] = bindings.as_slice() else {
            anyhow::bail!("expected two conversation bindings, got {bindings:?}")
        };
        ensure!(
            first.0 != second.0 && first.1 == second.1 && !first.2 && second.2,
            "new process did not restore the original conversation: {bindings:?}"
        );
    } else {
        ensure!(
            bindings.len() == 1,
            "expected one conversation binding, got {bindings:?}"
        );
    }
    for (_, run_id, expected) in completed {
        let text = projected_run_text(&events, &run_id);
        ensure!(
            text.trim() == expected,
            "run {run_id} projected {text:?}; expected {expected:?}"
        );
    }
    Ok(())
}

async fn decide_or_cancel(
    api: &GatewayAgentApi,
    id: &SessionId,
    follow_url: &str,
    release_draft: &std::path::Path,
) -> anyhow::Result<()> {
    let mut partial_id = String::new();
    let approved = format!("approved {}", "é".repeat(5000));
    for cancel in [false, true] {
        let run = start_text_run(api, id, "Request permission").await?;
        if !cancel {
            let snapshot = tokio::time::timeout(Duration::from_secs(25), async {
                loop {
                    let page = follow::snapshot(follow_url, 0).await?;
                    if page.items.iter().any(|i| i.text == "I will inspect") {
                        break anyhow::Ok(page);
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .context("the external partial reply never reached follow")??;
            let draft = snapshot
                .items
                .iter()
                .find(|item| item.text == "I will inspect")
                .unwrap();
            ensure!(draft.key.run_id == run.id && draft.kind == api::SessionDraftKind::Assistant);
            partial_id = draft.key.item_id.clone();
            ensure!(follow::snapshot(follow_url, snapshot.head.seq).await? == snapshot);
            ensure!(
                !history(api, id)
                    .await?
                    .iter()
                    .any(|e| agent_entries(e).next().is_some())
            );
            fs::write(release_draft, b"continue")?;
        }
        let approval = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let read = api
                    .read_run(api::RunReadParams {
                        session_id: id.to_string(),
                        run_id: run.id.clone(),
                    })
                    .await?
                    .run;
                if let Some(approval) = read.pending_interactions.first() {
                    break anyhow::Ok(approval.interaction_id.clone());
                }
                ensure!(
                    !matches!(
                        read.status,
                        api::RunStatus::Failed
                            | api::RunStatus::Cancelled
                            | api::RunStatus::Completed
                    ),
                    "run ended before requesting permission: {:?}",
                    read.failure
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
        let expected = if cancel {
            api.cancel_run(api::RunCancelParams {
                session_id: id.to_string(),
                run_id: run.id.clone(),
            })
            .await?;
            api::RunStatus::Cancelled
        } else {
            let answer = api
                .respond_interactions(api::InteractionsRespondParams {
                    session_id: id.to_string(),
                    responses: vec![api::InteractionResponseInput {
                        interaction_id: approval,
                        values: Default::default(),
                        action: api::InteractionAction::Accept,
                        note: None,
                    }],
                })
                .await?;
            ensure!(
                answer.results.len() == 1
                    && answer.results[0].status == api::InteractionResponseStatus::Responded,
                "permission result {:?}",
                answer.results
            );
            api::RunStatus::Completed
        };
        let terminal = wait_for_terminal_run(api, id, &run.id).await?;
        ensure!(
            terminal.status == expected,
            "expected {expected:?}, observed {:?}: {:?}",
            terminal.status,
            terminal.failure
        );
        ensure!(
            terminal.pending_interactions.is_empty(),
            "approval remained pending"
        );
        let events = history(api, id).await?;
        if !cancel {
            let items: Vec<_> = events.iter().flat_map(agent_entries).collect();
            ensure!(
                items
                    .iter()
                    .map(|item| entry_kind(item))
                    .collect::<Vec<_>>()
                    == [
                        "assistant",
                        "reasoning",
                        "toolCall",
                        "toolResult",
                        "assistant"
                    ]
            );
            ensure!(
                items[0].id == partial_id && items[0].text.as_deref() == Some("I will inspect it.")
            );
            use harness::storage::BlobStore;
            let metadata = harness::BlobRef::parse(
                items[0]
                    .provenance_ref
                    .as_ref()
                    .context("native ACP metadata")?,
            )?;
            let metadata: serde_json::Value =
                serde_json::from_slice(&pg_store_from_env().await?.read_bytes(&metadata).await?)?;
            ensure!(metadata == json!([{"metadata":{"_meta":{"language":"en"}},"textOffset":0}]));
            ensure!(items[1].text.as_deref() == Some("Checking locally."));
            ensure!(
                items[2].provenance_ref.is_some()
                    && items[3].provenance_ref.is_some()
                    && items[2].provider_item_id == items[3].provider_item_id
            );
            ensure!(items[3].text.as_deref() == Some("ready"));
            ensure!(
                items[3]
                    .display
                    .as_ref()
                    .and_then(|step| step.duration_ms)
                    .is_some_and(|ms| ms > 0)
            );
            ensure!(
                items[4].text.as_deref() == Some(&approved)
                    && !items[4].text_truncated
                    && terminal.output_text.as_deref() == Some(&approved)
                    && terminal.output.is_some()
            );
            ensure!(follow::snapshot(follow_url, 0).await?.items.is_empty());
        }
        let text = projected_run_text(&events, &run.id);
        let expected = if cancel {
            String::from("cancelled")
        } else {
            format!("I will inspect it.{approved}")
        };
        ensure!(
            text == expected,
            "expected peer receipt {expected:?}, observed {text:?}"
        );
    }
    Ok(())
}

fn projected_run_text(events: &[api::SessionEventView], run_id: &str) -> String {
    events
        .iter()
        .filter(|event| event.joins.run_id.as_deref() == Some(run_id))
        .flat_map(agent_entries)
        .filter(|entry| is_assistant(entry))
        .filter_map(|entry| entry.text.clone())
        .collect()
}

/// The entries an external agent committed in this event: its messages,
/// reasoning, tool calls and tool results, without the run's input.
fn agent_entries(event: &api::SessionEventView) -> impl Iterator<Item = &api::ContextEntryView> {
    let entries: &[api::ContextEntryView] = match &event.kind {
        SessionEventKindView::ExternalEntriesCommitted { entries } => entries,
        _ => &[],
    };
    entries.iter().filter(|entry| {
        matches!(
            entry.source,
            Some(api::ContextEntrySourceView::ExternalAgent { .. })
        )
    })
}

fn is_assistant(entry: &api::ContextEntryView) -> bool {
    entry_kind(entry) == "assistant"
}

/// Which kind of agent output an entry is.
fn entry_kind(entry: &api::ContextEntryView) -> &'static str {
    match entry.kind {
        api::ContextEntryKindView::Message {
            role: api::ContextMessageRoleView::Assistant,
        } => "assistant",
        api::ContextEntryKindView::ReasoningState => "reasoning",
        api::ContextEntryKindView::ToolCall { .. } => "toolCall",
        api::ContextEntryKindView::ToolResult { .. } => "toolResult",
        _ => "other",
    }
}

async fn history(
    api: &GatewayAgentApi,
    id: &SessionId,
) -> anyhow::Result<Vec<api::SessionEventView>> {
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let page = api
            .read_session_events(api::SessionEventsReadParams {
                session_id: id.to_string(),
                direction: api::SessionEventDirection::Forward,
                after,
                before: None,
                limit: Some(64),
                wait_ms: None,
            })
            .await?;
        all.extend(page.events);
        if page.complete {
            return Ok(all);
        }
        after = Some(page.next_cursor.context("missing forward cursor")?);
    }
}
