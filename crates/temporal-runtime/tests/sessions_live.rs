//! Live coverage for declared-session lifecycle, admission, context, checkpoints,
//! and provider-backed happy paths.

mod support;

use api::{
    AgentApiErrorKind, AgentApiService, ContextAppendEntry, ContextAppendParams,
    ContextAppendStatus, ContextEntryKindView, ContextMessageRoleView, FeaturesConfig,
    InlineAgentProfile, InputItem, ProfileDocument, ProfileInstructions, ProfileSource,
    RunListParams, RunStartParams, RunStartSource, SessionConfig, SessionConfigPutParams,
    SessionDeleteParams, SessionEventsReadParams, SessionLifecycleStatus, SessionListParams,
    SessionReadParams, SessionStartParams, SkillListParams, TimersFeature,
};
use api_projection::model_to_api;
use base64::Engine as _;
use harness::{
    CoreAgentCommand, SessionId,
    storage::{BlobStore, SessionStore},
};
use support::live::{
    LIVE_TEST_LOCK, fake_worker_activities, final_assistant_text, live_workflow_handle,
    openai_completions_live_model, openai_live_model, read_session_view, require_openai_live_env,
    require_storage_live_env, run_with_live_worker, start_text_run, wait_for_admission_failure,
    wait_for_session_lifecycle, wait_for_terminal_run,
};
use temporal_runtime::{gateway::GatewayAgentApi, pg_store_from_env, worker::WorkerActivities};
use temporal_workflow::{AgentAdmission, AgentAdmissionFailureKind, AgentSessionWorkflow};
use temporalio_client::{
    Client, WorkflowDescribeOptions, WorkflowSignalOptions, WorkflowTerminateOptions,
};

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_session_identity_appends_only_on_change() -> anyhow::Result<()> {
    use temporal_runtime::gateway::request_context::{RequestContext, with_request_context};
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, |client, task_queue, session_id| async move {
        let store = pg_store_from_env().await?;
        support::live::seed_agent_default(&store, &openai_live_model()).await?;
        let api = GatewayAgentApi::builder(client, store)
            .with_task_queue(task_queue)
            .build();
        let mut context = RequestContext::local(api::AccessScope::Universe {
            universe_id: api.universe_id(),
        });
        context.actor = Some("alice".into());
        context.token_name = Some("platform".into());
        with_request_context(context, async {
            let id = session_id.as_str().to_owned();
            api.start_session(SessionStartParams {
                engine: None,
                access: Some(api::AccessInput {
                    visibility: Some(api::Visibility::Restricted),
                }),
                session_id: Some(id.clone()),
                display_name: Some("Review".into()),
                metadata: std::collections::BTreeMap::from([(
                    "internal".into(),
                    "not-for-model".into(),
                )]),
                config: None,
                profile: None,
                delete_after_close_ms: None,
                integration: None,
            })
            .await?;
            let mut first = None;
            for step in 0..4 {
                if step == 2 {
                    api.rename_session(api::SessionRenameParams {
                        session_id: id.clone(),
                        display_name: Some("New review".into()),
                    })
                    .await?;
                } else if step == 3 {
                    api.share_session(api::SessionShareParams {
                        session_id: id.clone(),
                    })
                    .await?;
                }
                let run = start_text_run(&api, &session_id, "hello").await?;
                let finished = wait_for_terminal_run(&api, &session_id, &run.id).await?;
                assert_eq!(finished.status, api::RunStatus::Completed);
                let view = read_session_view(&api, &session_id).await?;
                assert_eq!(view.display_name_source, Some(api::DisplayNameSource::User));
                let entries: Vec<_> = view
                    .active_context
                    .entries
                    .iter()
                    .filter(|entry| {
                        entry.key.as_deref() == Some(harness::SESSION_IDENTITY_CONTEXT_KEY)
                    })
                    .collect();
                assert_eq!(entries.len(), [1, 1, 2, 3][step]);
                assert_eq!(
                    first.get_or_insert_with(|| entries[0].content.clone()),
                    &entries[0].content
                );
                let text = entries
                    .last()
                    .unwrap()
                    .text
                    .as_deref()
                    .expect("identity catalog");
                assert!(
                    text.contains(&id) && text.contains("Named by: user") && text.contains("alice"),
                    "{text}"
                );
                assert_eq!(text.contains("New review"), step >= 2);
                assert_eq!(text.contains("Visibility: universe"), step == 3);
                assert!(!text.contains("not-for-model"));
            }
            Ok(())
        })
        .await
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_failed_start_leaves_nothing_live() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, |client, task_queue, session_id| async move {
        let store = pg_store_from_env().await?;
        let model = openai_live_model();
        support::live::seed_agent_default(&store, &model).await?;
        let api = GatewayAgentApi::builder(client, store)
            .with_task_queue(task_queue)
            .build();

        // Only preparing the toolset shows that this choice names no tool, and that
        // happens during setup, after the workflow has opened the session.
        let job = std::collections::BTreeMap::from([(
            "failed-start".to_owned(),
            uuid::Uuid::new_v4().simple().to_string(),
        )]);
        let params = |id: Option<String>| SessionStartParams {
            engine: None,
            access: None,
            metadata: job.clone(),
            session_id: id,
            display_name: None,
            config: Some(
                SessionConfig {
                    model: Some(model_to_api(&model)),
                    generation: Some(api::GenerationConfig {
                        tool_choice: Some(api::ToolChoice::Specific {
                            tool_id: "typo".to_owned(),
                        }),
                        ..Default::default()
                    }),
                    ..SessionConfig::default()
                }
                .into(),
            ),
            profile: None,
            delete_after_close_ms: None,
            integration: None,
        };
        let listed = async || -> anyhow::Result<Vec<api::SessionSummaryView>> {
            Ok(api
                .list_sessions(SessionListParams {
                    metadata: job.clone(),
                    ..Default::default()
                })
                .await?
                .sessions)
        };

        // A server-allocated id the caller never learns: the real reason comes back
        // and the session is closed.
        let error = api
            .start_session(params(None))
            .await
            .expect_err("setup fails");
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest, "{error:?}");
        assert!(
            error.message.contains("missing active tool typo"),
            "{error:?}"
        );
        let rows = listed().await?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].lifecycle_status, SessionLifecycleStatus::Closed);
        assert!(rows[0].access.created_by.is_some(), "{:?}", rows[0].access);

        // A client-supplied id keeps its retry path and the caller can see it.
        let error = api
            .start_session(params(Some(session_id.as_str().to_owned())))
            .await
            .expect_err("setup fails");
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest, "{error:?}");
        let row = listed()
            .await?
            .into_iter()
            .find(|row| row.id == session_id.as_str())
            .expect("the session stays");
        assert_eq!(row.lifecycle_status, SessionLifecycleStatus::Open);
        assert!(row.access.created_by.is_some(), "{:?}", row.access);
        let error = api
            .start_session(params(Some(session_id.as_str().to_owned())))
            .await
            .expect_err("the retry fails the same way");
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest, "{error:?}");
        api.close_session(api::SessionCloseParams {
            session_id: session_id.as_str().to_owned(),
            force: true,
        })
        .await?;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal + Postgres + object store and OPENAI_API_KEY (costs real money)"]
async fn temporal_live_openai_standalone_compaction_and_continuation() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    require_openai_live_env()?;
    let model = openai_live_model();
    let activities = WorkerActivities::from_env().await?;
    run_with_live_worker(activities, |client, queue, session| {
        run_compaction_live_client(client, queue, session, model)
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal + Postgres + object store and ANTHROPIC_API_KEY (costs real money)"]
async fn temporal_live_anthropic_standalone_compaction_and_continuation() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    anyhow::ensure!(
        std::env::var("ANTHROPIC_API_KEY").is_ok_and(|key| !key.trim().is_empty()),
        "ANTHROPIC_API_KEY must be set"
    );
    let model = harness::ModelSelection {
        provider_id: "anthropic".into(),
        api_kind: harness::ProviderApiKind::AnthropicMessages,
        model: "claude-opus-5-5".into(),
    };
    let activities = WorkerActivities::from_env().await?;
    run_with_live_worker(activities, |client, queue, session| {
        run_compaction_live_client(client, queue, session, model)
    })
    .await
}

async fn run_compaction_live_client(
    client: Client,
    queue: String,
    session_id: SessionId,
    model: harness::ModelSelection,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    support::live::seed_agent_default(&store, &model).await?;
    support::live::provide_model_through_live_tests_vault(
        &client,
        store.config().universe_id,
        &model.provider_id,
    )
    .await?;
    let api = GatewayAgentApi::builder(client, store)
        .with_task_queue(queue)
        .build();
    let mut config = SessionConfig {
        model: Some(model_to_api(&model)),
        generation: Some(api::GenerationConfig {
            max_output_tokens: Some(2048),
            ..Default::default()
        }),
        context: Some(api::ContextConfig {
            compaction: Some(api::CompactionPolicy::Disabled),
            input_limit_tokens: None,
        }),
        ..Default::default()
    };
    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.to_string()),
        display_name: None,
        config: Some(config.clone().into()),
        profile: None,
        delete_after_close_ms: None,
        integration: None,
    })
    .await?;
    api.append_context(ContextAppendParams {
        session_id: session_id.to_string(),
        entries: vec![ContextAppendEntry { key: "client.compaction.history".into(), item: InputItem::Text {
            provenance_ref: None, origin: None,
            text: "The user's release codename is ZEPHYR-42. The release uses Postgres for session logs and content-addressed blobs. Preserve that exact codename for later questions.".into(),
        } }],
    }).await?;
    api.compact_context(api::ContextCompactParams {
        session_id: session_id.to_string(),
    })
    .await?;
    // The call returns once the compaction is accepted; events report how it ended.
    let finished = std::cell::Cell::new(None);
    support::live::wait_for_event(&api, &session_id, |kind| match kind {
        api::SessionEventKindView::ContextCompactionFinished { status, .. } => {
            finished.set(Some(*status));
            true
        }
        _ => false,
    })
    .await?;
    assert_eq!(
        finished.get(),
        Some(api::ContextCompactionStatus::Succeeded)
    );
    let view = read_session_view(&api, &session_id).await?;
    assert_eq!(
        view.config
            .as_ref()
            .and_then(api::SessionConfigDocument::as_core)
            .unwrap()
            .context
            .as_ref()
            .unwrap()
            .compaction,
        Some(api::CompactionPolicy::Disabled)
    );
    let provider_kind = if model.api_kind == harness::ProviderApiKind::AnthropicMessages {
        harness::ANTHROPIC_MESSAGES_COMPACTION_PROVIDER_KIND
    } else {
        harness::OPENAI_RESPONSES_COMPACTION_PROVIDER_KIND
    };
    assert!(
        view.active_context
            .entries
            .iter()
            .any(
                |entry| entry.content.provider_kind.as_deref() == Some(provider_kind)
                    && entry.kind == ContextEntryKindView::ProviderOpaque
            )
    );
    assert_eq!(
        view.active_context
            .compaction
            .as_ref()
            .unwrap()
            .effective_mode,
        api::ContextCompactionMode::Disabled
    );
    let run = start_text_run(
        &api,
        &session_id,
        "What is the user's release codename? Reply with just that codename.",
    )
    .await?;
    let run = wait_for_terminal_run(&api, &session_id, &run.id).await?;
    assert_eq!(run.status, api::RunStatus::Completed);
    assert!(
        final_assistant_text(&run)
            .unwrap_or_default()
            .contains("ZEPHYR-42")
    );

    // Proactive compaction uses the same hosted activity after token usage is observed,
    // when the next run starts.
    config.context.as_mut().unwrap().compaction = Some(api::CompactionPolicy::ProviderStandalone {
        compact_threshold_tokens: Some(500),
        target_tokens: None,
    });
    let view = read_session_view(&api, &session_id).await?;
    api.put_session_config(SessionConfigPutParams {
        session_id: session_id.to_string(),
        config: config.into(),
        expected_config_revision: Some(view.config_revision),
    })
    .await?;
    api.append_context(ContextAppendParams { session_id: session_id.to_string(), entries: vec![ContextAppendEntry {
        key: "client.compaction.reference".into(), item: InputItem::Text { provenance_ref: None, origin: None,
            text: "Routine reference: the release has completed its documentation review and awaits approval. ".repeat(100),
        }
    }] }).await?;
    let run = start_text_run(
        &api,
        &session_id,
        "Recall the release codename again. Reply with just the codename.",
    )
    .await?;
    let run = wait_for_terminal_run(&api, &session_id, &run.id).await?;
    assert_eq!(run.status, api::RunStatus::Completed);
    assert!(
        final_assistant_text(&run)
            .unwrap_or_default()
            .contains("ZEPHYR-42")
    );
    let next_run = start_text_run(&api, &session_id, "Reply with the word done.").await?;
    let next_run = wait_for_terminal_run(&api, &session_id, &next_run.id).await?;
    assert_eq!(next_run.status, api::RunStatus::Completed);
    support::live::wait_until(
        "hosted proactive compaction to finish",
        std::time::Duration::from_secs(60),
        async || {
            let view = read_session_view(&api, &session_id).await?;
            let events = api
                .read_session_events(SessionEventsReadParams {
                    session_id: session_id.to_string(),
                    direction: Default::default(),
                    before: None,
                    after: None,
                    limit: Some(500),
                    wait_ms: None,
                })
                .await?
                .events;
            Ok(!view.active_context.compaction.as_ref().unwrap().pending
                && events
                    .iter()
                    .filter(|event| {
                        matches!(
                            event.kind,
                            api::SessionEventKindView::ContextCompactionFinished { .. }
                        )
                    })
                    .count()
                    >= 2)
        },
    )
    .await?;
    let events = api
        .read_session_events(SessionEventsReadParams {
            session_id: session_id.to_string(),
            direction: Default::default(),
            before: None,
            after: None,
            limit: Some(500),
            wait_ms: None,
        })
        .await?
        .events;
    assert!(events.iter().any(|event| matches!(
        &event.kind,
        api::SessionEventKindView::ContextCompactionRequested {
            trigger: api::ContextCompactionTrigger::HighWatermark,
            ..
        }
    )));
    let finished: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            api::SessionEventKindView::ContextCompactionFinished {
                status,
                calls,
                usage,
                ..
            } => Some((status, calls, usage)),
            _ => None,
        })
        .collect();
    assert!(
        finished.len() >= 2,
        "manual and proactive compaction must both finish"
    );
    for (status, calls, usage) in finished {
        assert_eq!(*status, api::ContextCompactionStatus::Succeeded);
        assert!(*calls >= 1);
        assert!(
            usage
                .as_ref()
                .and_then(|usage| usage.input_tokens)
                .is_some()
        );
    }
    assert!(
        run.usage
            .as_ref()
            .and_then(|usage| usage.input_tokens)
            .is_some()
    );
    api.close_session(api::SessionCloseParams {
        session_id: session_id.to_string(),
        force: false,
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_session_start_then_run_start_completes_fake_runs() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_fake_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal + PostgreSQL"]
async fn temporal_live_event_long_poll_wakes_across_connections_and_falls_back_without_signals()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    require_storage_live_env()?;
    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, |client, task_queue, session_id| async move {
        use harness::{
            CoreAgentCodec, CoreAgentEvent, EnvironmentEvent, UncommittedCoreAgentEvent,
            storage::{AppendSessionEvents, CreateSession},
        };
        use std::{
            sync::Arc,
            time::{Duration, Instant},
        };
        let writer = pg_store_from_env().await?;
        let bus = store_pg::changes::ChangeBus::postgres(writer.pool().clone());
        let mut ready = bus.subscribe_all();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(ready.recv().await, Ok(None)) {
                    break;
                }
            }
        })
        .await?;
        let reader = Arc::new(
            store_pg::PgStore::new(writer.pool().clone(), writer.config().clone())
                .with_changes(bus),
        );
        let api = GatewayAgentApi::builder(client, reader)
            .with_task_queue(task_queue)
            .build();
        writer
            .create_session(CreateSession {
                session_id: session_id.clone(),
                display_name_source: None,
                display_name: None,
                metadata: Default::default(),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await?;
        let params = |after, wait_ms| SessionEventsReadParams {
            session_id: session_id.to_string(),
            direction: Default::default(),
            after,
            before: None,
            limit: Some(10),
            wait_ms: Some(wait_ms),
        };
        let append = async |store: &store_pg::PgStore, at| -> anyhow::Result<()> {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let head = store.head(&session_id).await?;
            let entry = CoreAgentCodec.encode_uncommitted(&UncommittedCoreAgentEvent {
                observed_at_ms: at,
                joins: Default::default(),
                event: CoreAgentEvent::Environment(EnvironmentEvent::ActiveEnvironmentCleared),
            })?;
            store
                .append(AppendSessionEvents {
                    session_id: session_id.clone(),
                    expected_head: head,
                    events: vec![entry],
                })
                .await?;
            Ok(())
        };
        let started = Instant::now();
        let (page, written) = tokio::join!(
            api.read_session_events(params(None, 5_000)),
            append(writer.as_ref(), 2)
        );
        written?;
        let page = page?;
        assert_eq!(page.events.len(), 1);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "notification should beat the five-second fallback"
        );
        // A publisher with local delivery only cannot wake the reader's bus.
        let silent = store_pg::PgStore::new(writer.pool().clone(), writer.config().clone());
        let (page, written) = tokio::join!(
            api.read_session_events(params(page.head_cursor, 250)),
            append(&silent, 3)
        );
        written?;
        assert_eq!(
            page?.events.len(),
            1,
            "the deadline re-read must find writes even without a signal"
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres + MinIO env"]
async fn temporal_live_session_checkpoints_and_bounded_run_reads() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_checkpoint_and_bounded_reads_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_session_lifecycle_list_and_closed_only_delete() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_lifecycle_delete_live_client).await
}

/// `session/read` is served from the store and asks the Temporal server, not a
/// worker, whether the execution is alive. The worker is gone for all of this.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_session_read_needs_no_worker_and_reports_a_dead_execution()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let started = std::rc::Rc::new(std::cell::RefCell::new(None));
    let captured = started.clone();
    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, |client, task_queue, session_id| async move {
        let store = pg_store_from_env().await?;
        support::live::seed_agent_default(&store, &openai_live_model()).await?;
        let api = GatewayAgentApi::builder(client.clone(), store)
            .with_task_queue(task_queue)
            .build();
        api.start_session(SessionStartParams {
            engine: None,
            access: None,
            metadata: Default::default(),
            session_id: Some(session_id.as_str().to_owned()),
            display_name: None,
            config: None,
            profile: None,
            delete_after_close_ms: None,
            integration: None,
        })
        .await?;
        captured.replace(Some((client, api, session_id)));
        Ok(())
    })
    .await?;
    let (client, api, session_id) = started.take().expect("session started");

    temporal_runtime::gateway::request_context::with_request_context(
        support::live::local_request_context().await?,
        async {
            let running = read_session_view(&api, &session_id).await?;
            assert_eq!(running.lifecycle_status, SessionLifecycleStatus::Open);
            assert_eq!(running.activity, api::SessionActivity::Idle);
            assert_eq!(running.execution_failure, None);

            live_workflow_handle(&client, &session_id)?
                .terminate(WorkflowTerminateOptions::default())
                .await?;
            let dead = read_session_view(&api, &session_id).await?;
            assert_eq!(dead.lifecycle_status, SessionLifecycleStatus::Open);
            assert_eq!(
                dead.execution_failure,
                Some(api::SessionExecutionFailureView::Terminated)
            );

            // The read records its observation, so lists now show it without querying Temporal.
            let listed = api
                .list_sessions(SessionListParams {
                    limit: Some(100),
                    ..Default::default()
                })
                .await?;
            let row = listed
                .sessions
                .iter()
                .find(|session| session.id == session_id.as_str())
                .expect("listed");
            assert_eq!(row.lifecycle_status, SessionLifecycleStatus::Open);
            assert_eq!(
                row.details.execution_failure,
                Some(api::SessionExecutionFailureView::Terminated)
            );

            // Force close reconciles the store, and a closed row skips the check.
            api.close_session(api::SessionCloseParams {
                session_id: session_id.as_str().to_owned(),
                force: true,
            })
            .await?;
            let closed = read_session_view(&api, &session_id).await?;
            assert_eq!(closed.lifecycle_status, SessionLifecycleStatus::Closed);
            assert_eq!(closed.execution_failure, None);

            let missing = api
                .read_session(SessionReadParams {
                    session_id: format!("{}-missing", session_id.as_str()),
                    run_limit: None,
                })
                .await
                .expect_err("no row and no execution");
            assert_eq!(missing.kind, AgentApiErrorKind::NotFound);
            Ok(())
        },
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_continue_as_new_completes_later_fake_run() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_continue_as_new_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_run_start_missing_session_returns_not_found() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_missing_session_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_admission_failures_do_not_poison_workflow() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_admission_failure_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_context_append_is_idempotent_and_projected() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_context_append_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, Postgres, Temporal, and OPENAI_API_KEY (costs real money)"]
async fn temporal_live_session_start_then_run_start_completes_openai_run() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    require_openai_live_env()?;

    let activities = WorkerActivities::from_env().await?;
    run_with_live_worker(activities, run_openai_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, Postgres, Temporal, and OPENAI_API_KEY (costs real money)"]
async fn temporal_live_provider_rejection_withdraws_the_input_and_the_session_continues()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    require_openai_live_env()?;

    let activities = WorkerActivities::from_env().await?;
    run_with_live_worker(activities, run_provider_rejection_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, Postgres, Temporal, and OPENAI_API_KEY (costs real money)"]
async fn temporal_live_openai_completions_tool_call_round_trip() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    require_openai_live_env()?;

    let activities = WorkerActivities::from_env().await?;
    run_with_live_worker(activities, |client, queue, session_id| {
        run_builtin_tool_live_client(client, queue, session_id, openai_completions_live_model())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, Postgres, Temporal, and OPENAI_API_KEY (costs real money)"]
async fn temporal_live_openai_responses_tool_call_round_trip() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    require_openai_live_env()?;
    let activities = WorkerActivities::from_env().await?;
    run_with_live_worker(activities, |client, queue, session_id| {
        run_builtin_tool_live_client(client, queue, session_id, openai_live_model())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, Postgres, Temporal, and ANTHROPIC_API_KEY (costs real money)"]
async fn temporal_live_anthropic_messages_tool_call_round_trip() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    anyhow::ensure!(
        std::env::var("ANTHROPIC_API_KEY").is_ok_and(|key| !key.trim().is_empty()),
        "ANTHROPIC_API_KEY must be set to run the Anthropic live test"
    );
    let model = harness::ModelSelection {
        api_kind: harness::ProviderApiKind::AnthropicMessages,
        provider_id: "anthropic".to_owned(),
        model: std::env::var("ANTHROPIC_MESSAGES_MODEL")
            .or_else(|_| std::env::var("ANTHROPIC_LIVE_MODEL"))
            .unwrap_or_else(|_| "claude-opus-5".to_owned()),
    };
    let activities = WorkerActivities::from_env().await?;
    run_with_live_worker(activities, |client, queue, session_id| {
        run_builtin_tool_live_client(client, queue, session_id, model)
    })
    .await
}

/// A universe whose own vault holds no model provider runs on the OpenAI key
/// of a shared vault attached to it, through the production wiring: the
/// vault is filled through its own address, attached at universe creation,
/// and found through the universe's list at every request.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, Postgres, Temporal, and OPENAI_API_KEY (costs real money)"]
async fn temporal_live_openai_run_uses_a_provider_from_an_attached_shared_vault()
-> anyhow::Result<()> {
    use api::{DeploymentApiService as _, VaultApiService as _};
    use std::{sync::Arc, time::Duration};
    use temporal_runtime::{
        DeploymentStores, UniverseRuntime,
        gateway::{
            GatewayDeploymentApi,
            request_context::{RequestContext, with_request_context},
        },
        worker::{sessions_worker, worker_runtime},
    };
    use temporal_workflow::{TemporalConnectionConfig, connect_temporal};

    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let provider_from_env = |vault: &str| support::live::provider_put_from_env(vault, "openai");

    let task_queue = format!("lightspeed-agent-live-{}", uuid::Uuid::new_v4().simple());
    let runtime = worker_runtime()?;
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let universes = Arc::new(UniverseRuntime::new(
        client.clone(),
        task_queue.clone(),
        None,
        DeploymentStores::from_env().await?,
    )?);
    let deployment = GatewayDeploymentApi::new(universes.clone());
    let activities = WorkerActivities::with_runtime(universes.clone());
    let mut worker = sessions_worker(&runtime, client.clone(), task_queue, activities)?;
    let shutdown_worker = worker.shutdown_handle();
    let worker_future = async { worker.run().await.map_err(anyhow::Error::from) };
    tokio::pin!(worker_future);

    let universe_id = uuid::Uuid::new_v4();
    let handle = format!(
        "live-vault-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    let session_id = SessionId::new(format!("shared_vault_{}", uuid::Uuid::new_v4().simple()));
    let model = openai_live_model();
    let as_deployment = || RequestContext::local(api::AccessScope::Deployment);

    let client_future = with_request_context(
        RequestContext::local(api::AccessScope::Universe { universe_id }),
        async {
            // Setup fails inside this future, so the cleanup below runs for it
            // too: a vault holding a real key never outlives the test.
            let vault_id = with_request_context(as_deployment(), async {
                let vault = deployment
                    .create_vault(api::DeploymentVaultCreateParams {
                        vault_id: None,
                        handle: handle.clone(),
                        display_name: Some("Live test vault".to_owned()),
                        metadata: Default::default(),
                    })
                    .await?
                    .vault;
                let declared = deployment
                    .shared_vault_api(&handle)
                    .await?
                    .put_credential_provider(provider_from_env(&handle)?)
                    .await?;
                anyhow::ensure!(declared.provider.vault == vault.vault_id);
                anyhow::ensure!(
                    !declared.provider.bindable,
                    "a shared key stays off machines"
                );
                deployment
                    .create_universe(api::DeploymentUniverseCreateParams {
                        universe_id: universe_id.to_string(),
                        handle: None,
                        metadata: Default::default(),
                        protected: false,
                        expires_at_ms: None,
                        vaults: vec![handle.clone()],
                    })
                    .await?;
                anyhow::Ok(vault.vault_id)
            })
            .await?;
            let api = universes.state_for(universe_id).await?.api.clone();
            let own = api
                .list_credential_providers(api::CredentialProviderListParams {
                    vault: universe_id.to_string(),
                })
                .await?;
            anyhow::ensure!(
                own.providers.is_empty(),
                "the universe's own vault is empty"
            );
            let listed = api
                .list_universe_vaults(api::UniverseVaultListParams {})
                .await?;
            anyhow::ensure!(
                listed.vaults.iter().any(|vault| vault.vault_id == vault_id
                    && vault
                        .providers
                        .iter()
                        .any(|provider| provider.provider_id == "model:openai")),
                "the attached vault's provider is listed under its vault: {:?}",
                listed.vaults
            );
            let models = api
                .list_models(api::ModelListParams {
                    selectable_only: true,
                })
                .await?;
            let openai = models
                .providers
                .iter()
                .find(|provider| provider.provider_id == "openai")
                .expect("the built-in provider is listed");
            anyhow::ensure!(
                openai.credential_source == api::ModelProviderCredentialSource::Vault
                    && openai.vault.as_deref() == Some(vault_id.as_str())
                    && openai.error.is_none(),
                "openai resolves from the shared vault: {openai:?}"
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
            let run = start_text_run(&api, &session_id, "Reply with the word vault.").await?;
            let run = wait_for_terminal_run(&api, &session_id, &run.id).await?;
            anyhow::ensure!(
                run.status == api::RunStatus::Completed,
                "the run completes on the shared vault's key: {run:?}"
            );
            anyhow::Ok(())
        },
    );
    tokio::pin!(client_future);

    let mut worker_stopped = false;
    let client_result = tokio::select! {
        worker_result = worker_future.as_mut() => {
            worker_stopped = true;
            match worker_result {
                Ok(()) => Err(anyhow::anyhow!("Temporal worker stopped before the live test completed")),
                Err(error) => Err(error.context("Temporal worker failed")),
            }
        }
        client_result = support::live::bounded_live_test(
            "shared vault session",
            support::live::LIVE_TEST_BUDGET,
            client_future.as_mut(),
        ) => client_result,
    };

    let workflow_id = temporal_workflow::compose_workflow_id(universe_id, &session_id);
    let _ = client
        .get_workflow_handle::<AgentSessionWorkflow>(workflow_id)
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("shared vault live test cleanup")
                .build(),
        )
        .await;
    // Runs whatever failed above, setup included.
    let cleanup =
        support::live::remove_test_vault_and_universe(&deployment, universe_id, &handle).await;
    let shutdown = if worker_stopped {
        Ok(())
    } else {
        shutdown_worker();
        tokio::time::timeout(Duration::from_secs(10), worker_future.as_mut())
            .await
            .map_err(|_| anyhow::anyhow!("Temporal worker did not shut down within 10 seconds"))
            .and_then(|result| result)
    };
    client_result.and(cleanup).and(shutdown)
}

async fn run_checkpoint_and_bounded_reads_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client, store.clone())
        .with_task_queue(task_queue)
        .build();

    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: Some("Checkpoint and bounded reads live test".to_owned()),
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

    let mut run_ids = Vec::new();
    for index in 0..21 {
        let started = start_text_run(&api, &session_id, &format!("bounded run {index}")).await?;
        wait_for_terminal_run(&api, &session_id, &started.id).await?;
        run_ids.push(started.id);
    }

    let default_page = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?;
    assert_eq!(default_page.session.runs.len(), 20);
    assert!(default_page.has_older_runs);
    assert_eq!(
        default_page
            .session
            .runs
            .iter()
            .map(|run| run.id.as_str())
            .collect::<Vec<_>>(),
        run_ids[1..]
            .iter()
            .rev()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );

    let older_page = api
        .list_runs(RunListParams {
            session_id: session_id.as_str().to_owned(),
            cursor: default_page.next_run_cursor,
            limit: None,
        })
        .await?;
    assert_eq!(older_page.runs.len(), 1);
    assert_eq!(older_page.runs[0].id, run_ids[0]);
    assert!(!older_page.has_older_runs);
    assert!(older_page.next_cursor.is_none());

    let limited_page = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: Some(3),
        })
        .await?;
    assert_eq!(limited_page.session.runs.len(), 3);
    assert!(limited_page.has_older_runs);
    assert_eq!(
        limited_page
            .session
            .runs
            .iter()
            .map(|run| run.id.as_str())
            .collect::<Vec<_>>(),
        run_ids[18..]
            .iter()
            .rev()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );

    let record = store
        .load_session(&session_id)
        .await?
        .expect("live session exists");
    let checkpoint = store
        .load_checkpoint(&session_id)
        .await?
        .expect("terminal cadence writes a checkpoint");
    assert!(checkpoint.through_seq < record.head.as_ref().expect("session head").seq);
    let checkpoint_bytes = store.read_bytes(&checkpoint.state_ref).await?;
    assert_eq!(checkpoint_bytes.len() as u64, checkpoint.byte_len);
    assert!(!checkpoint_bytes.is_empty());

    sqlx::query(
        "UPDATE session_checkpoints SET format_version = 999 WHERE universe_id = $1 AND session_id = $2",
    )
    .bind(store.config().universe_id)
    .bind(session_id.as_str())
    .execute(store.pool())
    .await?;
    let fallback = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: Some(1),
        })
        .await?;
    assert_eq!(fallback.session.runs.len(), 1);
    assert_eq!(fallback.session.runs[0].id, run_ids[20]);

    let fallback_record = store
        .load_session(&session_id)
        .await?
        .expect("fallback live session exists");
    let repaired = store
        .load_checkpoint(&session_id)
        .await?
        .expect("full replay repairs a rejected checkpoint");
    assert_eq!(
        repaired.format_version,
        harness::SESSION_CHECKPOINT_FORMAT_VERSION
    );
    assert_eq!(
        repaired.through_seq,
        fallback_record.head.as_ref().expect("fallback head").seq
    );
    assert!(repaired.through_seq > checkpoint.through_seq);

    let repair_run = start_text_run(&api, &session_id, "checkpoint repair").await?;
    wait_for_terminal_run(&api, &session_id, &repair_run.id).await?;
    let repaired_record = store
        .load_session(&session_id)
        .await?
        .expect("repaired live session exists");
    let after_one_more_run = store
        .load_checkpoint(&session_id)
        .await?
        .expect("repaired checkpoint remains available");
    assert_eq!(after_one_more_run.through_seq, repaired.through_seq);
    assert!(
        after_one_more_run.through_seq < repaired_record.head.as_ref().expect("repaired head").seq
    );

    // A run this short projects whole.
    let detail = api
        .read_run(api::RunReadParams {
            session_id: session_id.as_str().to_owned(),
            run_id: repair_run.id.clone(),
        })
        .await?;
    assert_eq!(detail.run.id, repair_run.id);
    assert_eq!(detail.run.status, api::RunStatus::Completed);
    assert!(detail.run.started_at_ms.is_some());
    assert!(detail.run.finished_at_ms.is_some());
    assert!(matches!(
        detail.run.source,
        api::RunViewSource::Input { .. }
    ));
    assert!(detail.run.entries.iter().any(|entry| {
        matches!(
            entry.kind,
            ContextEntryKindView::Message {
                role: ContextMessageRoleView::Assistant,
            }
        )
    }));

    api.close_session(api::SessionCloseParams {
        session_id: session_id.as_str().to_owned(),
        force: false,
    })
    .await?;
    wait_for_session_lifecycle(&api, &session_id, SessionLifecycleStatus::Closed).await?;
    api.delete_session(SessionDeleteParams {
        shared_only: false,
        soft_delete: false,
        session_id: session_id.as_str().to_owned(),
        cascade: false,
    })
    .await?;
    assert!(store.load_checkpoint(&session_id).await?.is_none());
    Ok(())
}

async fn run_fake_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client.clone(), store)
        .with_task_queue(task_queue)
        .build();

    let started = api
        .start_session(SessionStartParams {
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
    assert_eq!(started.session.id, session_id.as_str());
    let started_view = read_session_view(&api, &session_id).await?;
    assert!(
        !started_view
            .active_context
            .entries
            .iter()
            .any(
                |entry| entry.key.as_deref() == Some(tools::catalog::VFS_CATALOG_CONTEXT_KEY)
                    && matches!(entry.kind, ContextEntryKindView::Catalog { .. })
            )
    );

    let mut enabled_config = started_view
        .config
        .clone()
        .and_then(api::SessionConfigDocument::into_core)
        .expect("started session config");
    let mut enabled_features = enabled_config.features.unwrap_or_default();
    enabled_features.vfs = Some(api::VfsFeature {
        working_directory: None,
        version: api::CURRENT_FEATURE_VERSION,
        workspaces: Vec::new(),
        prompts: None,
        skills: None,
    });
    enabled_features.environments = Some(api::EnvironmentsFeature {
        version: api::CURRENT_FEATURE_VERSION,
        selection: false,
        prompts: None,
        skills: None,
        environments: Vec::new(),
    });
    enabled_config.features = Some(enabled_features);
    let enabled = api
        .put_session_config(SessionConfigPutParams {
            session_id: session_id.as_str().to_owned(),
            expected_config_revision: Some(started.session.config_revision),
            config: enabled_config.into(),
        })
        .await?;
    let enabled_view = read_session_view(&api, &session_id).await?;
    assert!(
        enabled_view
            .active_context
            .entries
            .iter()
            .any(
                |entry| entry.key.as_deref() == Some(tools::catalog::VFS_CATALOG_CONTEXT_KEY)
                    && matches!(entry.kind, ContextEntryKindView::Catalog { .. })
            )
    );
    let selection_tool_ids = [
        "environment.list",
        "environment.activate",
        "environment.deactivate",
    ];
    assert!(
        enabled_view
            .active_tools
            .tools
            .iter()
            .any(|tool| { tool.tool_id == "environment.read" })
    );
    assert!(selection_tool_ids.iter().all(|name| {
        enabled_view
            .active_tools
            .tools
            .iter()
            .all(|tool| tool.tool_id != *name)
    }));

    let mut selection_config = enabled_view
        .config
        .clone()
        .and_then(api::SessionConfigDocument::into_core)
        .expect("enabled session config");
    selection_config
        .features
        .as_mut()
        .and_then(|features| features.environments.as_mut())
        .expect("environment feature")
        .selection = true;
    let selection_enabled = api
        .put_session_config(SessionConfigPutParams {
            session_id: session_id.as_str().to_owned(),
            expected_config_revision: Some(enabled.session.config_revision),
            config: selection_config.into(),
        })
        .await?;
    let selection_enabled_view = read_session_view(&api, &session_id).await?;
    assert!(selection_tool_ids.iter().all(|name| {
        selection_enabled_view
            .active_tools
            .tools
            .iter()
            .any(|tool| tool.tool_id == *name)
    }));
    assert!(
        selection_enabled_view
            .active_tools
            .tools
            .iter()
            .any(|tool| { tool.tool_id == "environment.read" })
    );

    let mut disabled_config = selection_enabled_view
        .config
        .clone()
        .and_then(api::SessionConfigDocument::into_core)
        .expect("enabled session config");
    if let Some(features) = disabled_config.features.as_mut() {
        features.vfs = None;
        features.environments = None;
    }
    api.put_session_config(SessionConfigPutParams {
        session_id: session_id.as_str().to_owned(),
        expected_config_revision: Some(selection_enabled.session.config_revision),
        config: disabled_config.into(),
    })
    .await?;
    let disabled_view = read_session_view(&api, &session_id).await?;
    assert!(
        !disabled_view
            .active_context
            .entries
            .iter()
            .any(
                |entry| entry.key.as_deref() == Some(tools::catalog::VFS_CATALOG_CONTEXT_KEY)
                    && matches!(entry.kind, ContextEntryKindView::Catalog { .. })
            )
    );

    let first = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "hello temporal agent".to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    let first_run = wait_for_terminal_run(&api, &session_id, &first.run.id).await?;
    let first_output = final_assistant_text(&first_run).expect("first assistant output");
    assert!(first_output.contains("Fake agent completed run"));

    let second = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: Some("live-retry-1".to_owned()),
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "second session-start input".to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    let second_run = wait_for_terminal_run(&api, &session_id, &second.run.id).await?;
    let second_output = final_assistant_text(&second_run).expect("second assistant output");
    assert!(second_output.contains("Fake agent completed run"));

    // Retried session/runs/start with the same submission id and input returns the
    // original run instead of starting a second one.
    let retried = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: Some("live-retry-1".to_owned()),
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "second session-start input".to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    assert_eq!(retried.run.id, second.run.id);

    // Same submission id with different input is a typed rejection.
    let mismatch = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: Some("live-retry-1".to_owned()),
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "different input".to_owned(),
                }],
            },
            config: None,
        })
        .await;
    let mismatch_error = mismatch.expect_err("duplicate submission with different input fails");
    assert_eq!(mismatch_error.kind, api::AgentApiErrorKind::Rejected);

    // Retried session/start with the same session id returns the session.
    let restarted = api
        .start_session(SessionStartParams {
            engine: None,
            access: None,
            metadata: Default::default(),
            session_id: Some(session_id.as_str().to_owned()),
            display_name: None,
            config: None,
            profile: None,
            delete_after_close_ms: None,
            integration: None,
        })
        .await?;
    assert_eq!(restarted.session.id, session_id.as_str());

    let read = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?;
    assert!(read.session.runs.len() >= 2);

    let events = api
        .read_session_events(SessionEventsReadParams {
            direction: Default::default(),
            before: None,
            wait_ms: Some(2_000),
            session_id: session_id.as_str().to_owned(),
            after: None,
            limit: Some(64),
        })
        .await?;
    assert!(!events.events.is_empty());

    // Long-poll at the head: no new events, so the read parks until the
    // wait elapses and returns an empty page with no cursor movement.
    let head_cursor = events.head_cursor;
    let parked_started = std::time::Instant::now();
    let parked = api
        .read_session_events(SessionEventsReadParams {
            direction: Default::default(),
            before: None,
            wait_ms: Some(1_000),
            session_id: session_id.as_str().to_owned(),
            after: head_cursor,
            limit: Some(64),
        })
        .await?;
    assert!(parked.events.is_empty());
    assert!(parked.complete);
    assert!(parked_started.elapsed() >= std::time::Duration::from_millis(900));

    let handle = live_workflow_handle(&client, &session_id)?;
    let _ = handle
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("agent live test cleanup")
                .build(),
        )
        .await;
    Ok(())
}

async fn run_lifecycle_delete_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    run_lifecycle_delete_mode(
        client.clone(),
        task_queue.clone(),
        session_id.clone(),
        false,
    )
    .await?;
    run_lifecycle_delete_mode(
        client,
        task_queue,
        SessionId::new(format!("{session_id}-soft")),
        true,
    )
    .await
}

async fn run_lifecycle_delete_mode(
    client: Client,
    task_queue: String,
    session_id: SessionId,
    soft_delete: bool,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client, store.clone())
        .with_task_queue(task_queue)
        .build();

    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: Some("Lifecycle delete live test".to_owned()),
        config: None,
        profile: None,
        delete_after_close_ms: None,
        integration: None,
    })
    .await?;

    let listed = api.list_sessions(SessionListParams::default()).await?;
    let open_summary = listed
        .sessions
        .iter()
        .find(|summary| summary.id == session_id.as_str())
        .expect("started session is listed");
    assert_eq!(open_summary.lifecycle_status, SessionLifecycleStatus::Open);

    let delete_open = api
        .delete_session(SessionDeleteParams {
            shared_only: false,
            soft_delete,
            session_id: session_id.as_str().to_owned(),
            cascade: false,
        })
        .await
        .expect_err("open session deletion must be rejected");
    assert_eq!(delete_open.kind, AgentApiErrorKind::Rejected);

    api.close_session(api::SessionCloseParams {
        session_id: session_id.as_str().to_owned(),
        force: false,
    })
    .await?;

    let listed = api.list_sessions(SessionListParams::default()).await?;
    let closed_summary = listed
        .sessions
        .iter()
        .find(|summary| summary.id == session_id.as_str())
        .expect("closed session remains listed");
    assert_eq!(
        closed_summary.lifecycle_status,
        SessionLifecycleStatus::Closed
    );

    let deleted = api
        .delete_session(SessionDeleteParams {
            shared_only: false,
            soft_delete,
            session_id: session_id.as_str().to_owned(),
            cascade: false,
        })
        .await?;
    assert_eq!(
        deleted.session.lifecycle_status,
        SessionLifecycleStatus::Closed
    );

    let listed = api.list_sessions(SessionListParams::default()).await?;
    assert!(
        listed
            .sessions
            .iter()
            .all(|summary| summary.id != session_id.as_str())
    );
    let read_deleted = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await
        .expect_err("deleted session must not be readable");
    assert_eq!(read_deleted.kind, AgentApiErrorKind::NotFound);
    let retained: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sessions WHERE universe_id=$1 AND session_id=$2")
            .bind(store.config().universe_id)
            .bind(session_id.as_str())
            .fetch_one(store.pool())
            .await?;
    assert_eq!(retained, i64::from(soft_delete));
    if soft_delete {
        assert_eq!(
            store.purge_deleted_session(session_id.as_str()).await?,
            vec![session_id.as_str().to_owned()]
        );
    }
    Ok(())
}

async fn run_continue_as_new_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client.clone(), store)
        .with_task_queue(task_queue)
        .with_continue_as_new_history_threshold(1)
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

    let initial_temporal_run_id = live_workflow_handle(&client, &session_id)?
        .describe(WorkflowDescribeOptions::default())
        .await?
        .run_id()
        .to_owned();

    let first = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "first run before continue as new".to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    let first_run_id = first.run.id.clone();
    let first_run = wait_for_terminal_run(&api, &session_id, &first_run_id).await?;
    assert_eq!(first_run.id, first_run_id);
    let continued_temporal_run_id = live_workflow_handle(&client, &session_id)?
        .describe(WorkflowDescribeOptions::default())
        .await?
        .run_id()
        .to_owned();
    assert_ne!(
        continued_temporal_run_id, initial_temporal_run_id,
        "the active Lightspeed run should cross a Temporal execution boundary"
    );

    let second = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "second run after continue as new".to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    let second_run = wait_for_terminal_run(&api, &session_id, &second.run.id).await?;
    let second_output = final_assistant_text(&second_run).expect("second assistant output");
    assert!(second_output.contains("Fake agent completed run"));

    let read = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?;
    assert!(
        read.session.runs.len() >= 2,
        "projected session should include runs committed before and after continue-as-new"
    );

    // A no-op operation appends nothing and still grew the history. It must earn a
    // rollover, or an execution doing only such work grows to the server's limit.
    let before_noop_run_id = live_workflow_handle(&client, &session_id)?
        .describe(WorkflowDescribeOptions::default())
        .await?
        .run_id()
        .to_owned();
    api.list_skills(SkillListParams {
        session_id: session_id.as_str().to_owned(),
    })
    .await?;
    let waited = std::time::Instant::now();
    while live_workflow_handle(&client, &session_id)?
        .describe(WorkflowDescribeOptions::default())
        .await?
        .run_id()
        == before_noop_run_id
    {
        anyhow::ensure!(
            waited.elapsed() < std::time::Duration::from_secs(30),
            "a no-op operation did not roll the execution over"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    let handle = live_workflow_handle(&client, &session_id)?;
    let _ = handle
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("agent continue-as-new live test cleanup")
                .build(),
        )
        .await;
    Ok(())
}

async fn run_missing_session_live_client(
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

    let error = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "this should not create a session".to_owned(),
                }],
            },
            config: None,
        })
        .await
        .expect_err("missing session session/runs/start should fail");
    assert!(matches!(error.kind, AgentApiErrorKind::NotFound));
    Ok(())
}

async fn run_context_append_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client.clone(), store.clone())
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

    let first_text = "[Engineering] Alice (12:01): the deploy looks stuck";
    let second_text = "[Engineering] Bob (12:02): restarting the worker now";
    let uploaded = api
        .put_blobs(api::BlobPutParams {
            blobs: vec![api::BlobPutItem {
                bytes_base64: base64::engine::general_purpose::STANDARD.encode(first_text),
            }],
        })
        .await?;
    let borrowed = harness::BlobRef::parse(&uploaded.blobs[0].blob_ref)?;
    sqlx::query("UPDATE cas_blobs SET created_at_ms = 1, touched_at_ms = 1 WHERE universe_id = $1 AND digest = $2")
        .bind(store.config().universe_id)
        .bind(borrowed.as_str().trim_start_matches("sha256:"))
        .execute(store.pool())
        .await?;
    let appended = api
        .append_context(ContextAppendParams {
            session_id: session_id.as_str().to_owned(),
            entries: vec![
                ContextAppendEntry {
                    key: "channel.room.msg-1".to_owned(),
                    item: InputItem::TextRef {
                        provenance_ref: None,
                        origin: None,
                        blob_ref: borrowed.to_string(),
                    },
                },
                ContextAppendEntry {
                    key: "channel.room.msg-2".to_owned(),
                    item: InputItem::Text {
                        provenance_ref: None,
                        origin: None,
                        text: second_text.to_owned(),
                    },
                },
            ],
        })
        .await?;
    assert_eq!(
        appended
            .results
            .iter()
            .map(|result| (result.key.as_str(), result.status))
            .collect::<Vec<_>>(),
        vec![
            ("channel.room.msg-1", ContextAppendStatus::Applied),
            ("channel.room.msg-2", ContextAppendStatus::Applied)
        ]
    );
    assert!(
        store
            .blob_timestamps(&borrowed)
            .await?
            .expect("admitted blob")
            .1
            > 1,
        "admission must refresh a borrowed ref before signaling the workflow"
    );
    let first_revision = appended.context_revision;

    // Room events are visible as ordinary user-message context items.
    let read = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?;
    let context_texts: Vec<&str> = read
        .session
        .active_context
        .entries
        .iter()
        .filter_map(|entry| match entry.kind {
            ContextEntryKindView::Message {
                role: ContextMessageRoleView::User,
            } => entry.text.as_deref(),
            _ => None,
        })
        .collect();
    assert!(context_texts.contains(&first_text));
    assert!(context_texts.contains(&second_text));

    // Re-sending the same batch is a no-op: keys are the idempotency handle.
    let replayed = api
        .append_context(ContextAppendParams {
            session_id: session_id.as_str().to_owned(),
            entries: vec![
                ContextAppendEntry {
                    key: "channel.room.msg-1".to_owned(),
                    item: InputItem::Text {
                        provenance_ref: None,
                        origin: None,
                        text: first_text.to_owned(),
                    },
                },
                ContextAppendEntry {
                    key: "channel.room.msg-2".to_owned(),
                    item: InputItem::Text {
                        provenance_ref: None,
                        origin: None,
                        text: second_text.to_owned(),
                    },
                },
            ],
        })
        .await?;
    assert_eq!(
        replayed
            .results
            .iter()
            .map(|result| (result.key.as_str(), result.status))
            .collect::<Vec<_>>(),
        vec![
            ("channel.room.msg-1", ContextAppendStatus::Unchanged),
            ("channel.room.msg-2", ContextAppendStatus::Unchanged)
        ]
    );
    assert_eq!(replayed.context_revision, first_revision);

    // Same key with different content replaces the entry, which moves to the
    // end under a new id.
    let edited = api
        .append_context(ContextAppendParams {
            session_id: session_id.as_str().to_owned(),
            entries: vec![ContextAppendEntry {
                key: "channel.room.msg-2".to_owned(),
                item: InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "[Engineering] Bob (12:02): edited message".to_owned(),
                },
            }],
        })
        .await?;
    assert_eq!(
        edited
            .results
            .iter()
            .map(|result| (result.key.as_str(), result.status))
            .collect::<Vec<_>>(),
        vec![("channel.room.msg-2", ContextAppendStatus::Applied)]
    );
    assert!(edited.context_revision > first_revision);

    // Invalid input is rejected at admission with a typed error.
    let empty = api
        .append_context(ContextAppendParams {
            session_id: session_id.as_str().to_owned(),
            entries: Vec::new(),
        })
        .await;
    assert_eq!(
        empty.expect_err("empty append must fail").kind,
        AgentApiErrorKind::InvalidRequest
    );
    let blank_item = api
        .append_context(ContextAppendParams {
            session_id: session_id.as_str().to_owned(),
            entries: vec![ContextAppendEntry {
                key: "channel.room.msg-3".to_owned(),
                item: InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "   ".to_owned(),
                },
            }],
        })
        .await;
    assert_eq!(
        blank_item.expect_err("blank item must fail").kind,
        AgentApiErrorKind::InvalidRequest
    );

    // A run started after the appends completes normally with the room
    // context present in the session.
    let run = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "summarize the room".to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    let run = wait_for_terminal_run(&api, &session_id, &run.run.id).await?;
    let output = final_assistant_text(&run).expect("assistant output");
    assert!(output.contains("Fake agent completed run"));

    Ok(())
}

async fn run_admission_failure_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client.clone(), store)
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

    let handle = live_workflow_handle(&client, &session_id)?;
    handle
        .signal(
            AgentSessionWorkflow::submit_admissions,
            vec![AgentAdmission {
                // No run is active, so admission rejects this command; the
                // session must keep serving later admissions regardless.
                command: CoreAgentCommand::RequestRunSteering {
                    submission_id: harness::SubmissionId::new("steer-1"),
                    requested_by: None,
                    run_id: harness::RunId::new(1),
                    input: Vec::new(),
                },
                correlation_token: None,
            }],
            WorkflowSignalOptions::default(),
        )
        .await?;
    wait_for_admission_failure(
        &client,
        &session_id,
        AgentAdmissionFailureKind::RejectedCommand,
    )
    .await?;

    let run = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "valid run after malformed command".to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    let run = wait_for_terminal_run(&api, &session_id, &run.run.id).await?;
    let output = final_assistant_text(&run).expect("assistant output");
    assert!(output.contains("Fake agent completed run"));

    handle
        .signal(
            AgentSessionWorkflow::submit_admissions,
            vec![AgentAdmission {
                command: CoreAgentCommand::CloseSession { force: false },
                correlation_token: None,
            }],
            WorkflowSignalOptions::default(),
        )
        .await?;
    wait_for_session_lifecycle(&api, &session_id, SessionLifecycleStatus::Closed).await?;

    let error = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "run after close should be rejected".to_owned(),
                }],
            },
            config: None,
        })
        .await
        .expect_err("closed session session/runs/start should be rejected");
    assert!(matches!(error.kind, AgentApiErrorKind::Rejected));
    let session = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?;
    assert_eq!(
        session.session.lifecycle_status,
        SessionLifecycleStatus::Closed
    );

    let _ = handle
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("agent admission failure live test cleanup")
                .build(),
        )
        .await;
    Ok(())
}

async fn run_openai_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let instructions = "You are Agent in a live integration test. Do not call tools for this test. Reply with the exact phrase requested by the user.";
    let model = openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    support::live::provide_model_through_live_tests_vault(
        &client,
        store.config().universe_id,
        &model.provider_id,
    )
    .await?;
    let api = GatewayAgentApi::builder(client.clone(), store)
        .with_task_queue(task_queue)
        .build();

    let start = SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        config: None,
        profile: Some(ProfileSource::Inline {
            profile: Box::new(InlineAgentProfile {
                display_name: Some("OpenAI live test".to_owned()),
                description: None,
                document: ProfileDocument {
                    config: Some(SessionConfig::default()),
                    instructions: Some(ProfileInstructions::Text {
                        text: instructions.to_owned(),
                    }),
                    ..ProfileDocument::default()
                },
            }),
        }),
        delete_after_close_ms: None,
        integration: None,
    };
    api.start_session(start.clone()).await?;
    let session = read_session_view(&api, &session_id).await?;
    assert_eq!(
        session
            .config
            .as_ref()
            .and_then(api::SessionConfigDocument::as_core)
            .and_then(|config| config.model.as_ref()),
        Some(&model_to_api(&model)),
        "creation must persist the universe default"
    );

    let defaults = api
        .read_model_defaults(api::ModelDefaultsReadParams {})
        .await?
        .defaults;
    api.put_model_defaults(api::ModelDefaultsPutParams {
        slot: api::ModelDefaultSlot::AgentRun,
        model: None,
        expected_revision: Some(defaults.revision),
    })
    .await?;
    let missing = api
        .start_session(SessionStartParams {
            session_id: Some(format!("{session_id}_without_default")),
            ..start.clone()
        })
        .await
        .unwrap_err();
    assert_eq!(missing.kind, AgentApiErrorKind::ModelDefaultUnset);
    assert_eq!(
        missing.model_default_slot,
        Some(api::ModelDefaultSlot::AgentRun)
    );

    // Reopening and sparse updates use the stored model after policy is cleared.
    api.start_session(start.clone()).await?;
    let replaced = api
        .put_session_config(SessionConfigPutParams {
            session_id: session_id.as_str().to_owned(),
            config: SessionConfig::default().into(),
            expected_config_revision: Some(session.config_revision),
        })
        .await?
        .session;
    assert_eq!(
        read_session_view(&api, &session_id).await?.config,
        session.config
    );
    api.apply_profile(api::ProfileApplyParams {
        session_id: session_id.as_str().to_owned(),
        profile: start.profile.expect("inline test profile"),
        expected_config_revision: Some(replaced.config_revision),
        expected_tools_revision: None,
    })
    .await?;
    let reapplied = read_session_view(&api, &session_id).await?;
    assert_eq!(reapplied.config, session.config);

    let run = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "Reply with exactly: real llm agent ok".to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    let run = wait_for_terminal_run(&api, &session_id, &run.run.id).await?;
    let output = final_assistant_text(&run).expect("OpenAI assistant output");
    let normalized = output.to_lowercase();
    assert!(
        normalized.contains("real llm agent ok"),
        "expected real LLM marker in output: {output}"
    );
    assert!(
        !output.contains("Fake agent completed run"),
        "expected OpenAI-backed output, got fake output: {output}"
    );

    let handle = live_workflow_handle(&client, &session_id)?;
    let _ = handle
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("agent openai live test cleanup")
                .build(),
        )
        .await;
    Ok(())
}

async fn run_builtin_tool_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
    model: harness::ModelSelection,
) -> anyhow::Result<()> {
    // gpt-6-sol requires reasoning to be disabled when combining function
    // tools with Chat Completions. This fixture tests tool execution.
    let generation = (model.api_kind == harness::ProviderApiKind::OpenAiCompletions).then(|| {
        api::GenerationConfig {
            reasoning_effort: Some("none".to_owned()),
            ..Default::default()
        }
    });
    let store = pg_store_from_env().await?;
    support::live::seed_agent_default(&store, &model).await?;
    support::live::provide_model_through_live_tests_vault(
        &client,
        store.config().universe_id,
        &model.provider_id,
    )
    .await?;
    let api = GatewayAgentApi::builder(client.clone(), store)
        .with_task_queue(task_queue)
        .build();

    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        config: Some(SessionConfig {
            model: Some(model_to_api(&model)),
            generation,
            features: Some(FeaturesConfig {
                timers: Some(TimersFeature {
                    version: api::CURRENT_FEATURE_VERSION,
                }),
                ..FeaturesConfig::default()
            }),
            ..SessionConfig::default()
        }.into()),
        profile: Some(ProfileSource::Inline {
            profile: Box::new(InlineAgentProfile {
                display_name: Some("Built-in tool live test".to_owned()),
                description: None,
                document: ProfileDocument {
                    instructions: Some(ProfileInstructions::Text {
                        text: "You are in a live tool integration test. You must use the requested tools before replying, then follow the exact-output instruction.".to_owned(),
                    }),
                    ..ProfileDocument::default()
                },
            }),
        }),
        delete_after_close_ms: None,
        integration: None,
    })
    .await?;

    let run = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text { provenance_ref: None, origin: None,
                    text: "Call sleep with delay_ms=1, await the returned promise, then reply exactly: temporal tool ok".to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    let run = wait_for_terminal_run(&api, &session_id, &run.run.id).await?;
    let events = api
        .read_session_events(SessionEventsReadParams {
            direction: Default::default(),
            before: None,
            session_id: session_id.as_str().to_owned(),
            after: None,
            limit: Some(500),
            wait_ms: Some(0),
        })
        .await?
        .events;
    anyhow::ensure!(
        run.status == api::RunStatus::Completed,
        "provider tool run ended with {:?}: {:?}",
        run.status,
        events
            .iter()
            .filter(|event| matches!(&event.kind, api::SessionEventKindView::RunFailed { run_id, .. } if run_id == &run.id))
            .map(|event| &event.kind)
            .collect::<Vec<_>>()
    );
    let output = final_assistant_text(&run).expect("assistant output");
    assert!(
        output.to_lowercase().contains("temporal tool ok"),
        "expected completion marker: {output}"
    );
    let content = events
        .iter()
        .find_map(|event| match &event.kind {
            api::SessionEventKindView::RunCompleted { run_id, output } if run_id == &run.id => {
                output.clone()
            }
            _ => None,
        })
        .expect("completed run output descriptor");
    if model.api_kind == harness::ProviderApiKind::OpenAiCompletions {
        assert_eq!(content.mime.as_deref(), Some("application/json"));
        assert_eq!(
            content.provider_kind.as_deref(),
            Some("openai.completions.message")
        );
    }
    assert_eq!(run.output.as_ref(), Some(&content));
    assert_eq!(run.output_text.as_deref(), Some(output));
    assert!(
        run.entries.iter().any(|entry| matches!(
            &entry.kind,
            ContextEntryKindView::ToolCall { name, .. } if name == tools::concurrency::SLEEP_TOOL_NAME
        )),
        "expected sleep tool call in run entries: {:?}",
        run.entries
    );
    for (name, id) in [
        ("sleep", "concurrency.sleep"),
        ("await", "concurrency.await"),
    ] {
        let call = run
            .tool_batches
            .iter()
            .flat_map(|batch| &batch.calls)
            .find(|call| call.tool_name == name)
            .unwrap_or_else(|| panic!("expected {name} call"));
        assert_eq!(call.tool_id.as_deref(), Some(id));
        assert_eq!(call.status, api::ToolItemStatus::Succeeded);
    }
    assert!(
        run.entries.iter().any(|entry| matches!(
            &entry.kind,
            ContextEntryKindView::ToolResult {
                is_error: false,
                ..
            }
        )),
        "expected successful tool result"
    );

    let handle = live_workflow_handle(&client, &session_id)?;
    let _ = handle
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("agent built-in tool live test cleanup")
                .build(),
        )
        .await;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_session_metadata_is_stamped_filtered_and_replaced() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_session_metadata_live_client).await
}

async fn run_session_metadata_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    use std::collections::BTreeMap;

    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client, store)
        .with_task_queue(task_queue)
        .build();
    let pair = |key: &str, value: &str| (key.to_owned(), value.to_owned());
    // The job value is unique per run so the filter isolates this session
    // in the shared live universe.
    let job = BTreeMap::from([
        pair("source", "harbor"),
        pair("job", &format!("job-{}", session_id.as_str())),
    ]);

    let started = api
        .start_session(SessionStartParams {
            engine: None,
            access: None,
            session_id: Some(session_id.as_str().to_owned()),
            display_name: Some("Metadata live test".to_owned()),
            metadata: job.clone(),
            config: None,
            profile: None,
            delete_after_close_ms: None,
            integration: None,
        })
        .await?;
    assert_eq!(started.session.id, session_id.as_str());

    // Containment: the full map finds it, an extra pair does not.
    let listed = api
        .list_sessions(SessionListParams {
            metadata: job.clone(),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        listed
            .sessions
            .iter()
            .map(|summary| summary.id.as_str())
            .collect::<Vec<_>>(),
        vec![session_id.as_str()]
    );
    assert_eq!(listed.sessions[0].metadata, job);
    let mut extra = job.clone();
    extra.insert("trial".to_owned(), "9".to_owned());
    let listed = api
        .list_sessions(SessionListParams {
            metadata: extra,
            ..Default::default()
        })
        .await?;
    assert!(listed.sessions.is_empty());
    let read = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?;
    assert_eq!(read.session.metadata, job);

    // Put replaces the whole map without touching updatedAtMs.
    let before = read.session.updated_at_ms;
    let replaced = api
        .put_session_metadata(api::SessionMetadataPutParams {
            session_id: session_id.as_str().to_owned(),
            metadata: BTreeMap::from([pair("owner", "live")]),
        })
        .await?;
    assert_eq!(
        replaced.session.metadata,
        BTreeMap::from([pair("owner", "live")])
    );
    assert_eq!(replaced.session.updated_at_ms, before);
    let listed = api
        .list_sessions(SessionListParams {
            metadata: job.clone(),
            ..Default::default()
        })
        .await?;
    assert!(listed.sessions.is_empty());

    // The registration bounds apply at start and at put.
    let reserved = api
        .start_session(SessionStartParams {
            engine: None,
            access: None,
            session_id: Some(format!("{}-reserved", session_id.as_str())),
            display_name: None,
            metadata: BTreeMap::from([pair("lightspeed.owner", "x")]),
            config: None,
            profile: None,
            delete_after_close_ms: None,
            integration: None,
        })
        .await
        .expect_err("reserved prefix is rejected at start");
    assert_eq!(reserved.kind, AgentApiErrorKind::InvalidRequest);
    let oversized = api
        .put_session_metadata(api::SessionMetadataPutParams {
            session_id: session_id.as_str().to_owned(),
            metadata: BTreeMap::from([pair("k", &"v".repeat(257))]),
        })
        .await
        .expect_err("oversized value is rejected at put");
    assert_eq!(oversized.kind, AgentApiErrorKind::InvalidRequest);

    api.close_session(api::SessionCloseParams {
        session_id: session_id.as_str().to_owned(),
        force: true,
    })
    .await?;
    Ok(())
}

/// An image the provider cannot process: admission sees a PNG signature, the
/// runtime cannot read its header and sends it unchanged, and the provider
/// rejects the whole request. The run fails as `requestRejected` and its
/// message is the provider's own text, not a runtime wrapper. No model took the
/// input, so it leaves the active context and the next run succeeds.
async fn run_provider_rejection_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    support::live::provide_model_through_live_tests_vault(
        &client,
        store.config().universe_id,
        &model.provider_id,
    )
    .await?;
    let api = GatewayAgentApi::builder(client, store)
        .with_task_queue(task_queue)
        .build();
    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: Some("Provider rejection live test".to_owned()),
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

    let mut corrupt = b"\x89PNG\r\n\x1a\n".to_vec();
    corrupt.extend(std::iter::repeat_n(0x5a, 4096));
    let blob_ref = api
        .put_blobs(api::BlobPutParams {
            blobs: vec![api::BlobPutItem {
                bytes_base64: base64::engine::general_purpose::STANDARD.encode(&corrupt),
            }],
        })
        .await?
        .blobs
        .remove(0)
        .blob_ref;
    let run = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![
                    InputItem::Media {
                        origin: None,
                        blob_ref,
                        mime: "image/png".to_owned(),
                        kind: api::MediaKind::Image,
                        name: Some("corrupt.png".to_owned()),
                    },
                    InputItem::Text {
                        provenance_ref: None,
                        origin: None,
                        text: "Describe this image.".to_owned(),
                    },
                ],
            },
            config: None,
        })
        .await?;
    let run = wait_for_terminal_run(&api, &session_id, run.run.id.as_str()).await?;
    assert_eq!(run.status, api::RunStatus::Failed);

    let events = api
        .read_session_events(SessionEventsReadParams {
            direction: Default::default(),
            before: None,
            session_id: session_id.as_str().to_owned(),
            after: None,
            limit: Some(500),
            wait_ms: None,
        })
        .await?
        .events;
    let (kind, message, attributed) = events
        .iter()
        .find_map(|event| match &event.kind {
            api::SessionEventKindView::RunFailed {
                run_id,
                kind,
                message,
                entry_ids,
            } if run_id.as_str() == run.id.as_str() => {
                Some((*kind, message.clone(), entry_ids.clone()))
            }
            _ => None,
        })
        .expect("runFailed event");
    assert_eq!(kind, api::RunFailureKindView::RequestRejected, "{message}");
    assert!(!message.is_empty());
    assert!(
        !message.contains("core agent") && !message.contains("provider call failed"),
        "the provider's message is kept without runtime wrapping: {message}"
    );

    // The provider never took the input, so the session withdrew it before the
    // run failed: both entries, joined to the run, ahead of `runFailed`.
    let input: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            api::SessionEventKindView::ContextEntriesApplied { entries, .. } => Some(entries),
            _ => None,
        })
        .flatten()
        .filter(|entry| {
            matches!(
                &entry.source,
                Some(api::ContextEntrySourceView::RunInput { run_id, .. })
                    if run_id.as_str() == run.id.as_str()
            )
        })
        .map(|entry| entry.id.clone())
        .collect();
    assert!(input.len() >= 2, "the image and the text: {input:?}");
    // Attribution is best effort: the provider's message may cite no position.
    // What it does name is this run's input, the only entries the request had
    // besides instructions, and the run read back says the same as the event.
    assert!(
        attributed.iter().all(|entry_id| input.contains(entry_id)),
        "{attributed:?} are among {input:?}: {message}"
    );
    assert_eq!(
        run.failure.as_ref().map(|failure| &failure.entry_ids),
        Some(&attributed)
    );
    let withdrawn = events
        .iter()
        .find(|event| {
            matches!(
                event.kind,
                api::SessionEventKindView::ContextEntriesRemoved {
                    reason: api::ContextRemovalReason::InputRejected,
                    ..
                }
            )
        })
        .expect("the rejected input is withdrawn");
    assert_eq!(withdrawn.joins.run_id.as_deref(), Some(run.id.as_str()));
    let api::SessionEventKindView::ContextEntriesRemoved { entry_ids, .. } = &withdrawn.kind else {
        unreachable!("matched above");
    };
    assert_eq!(entry_ids, &input);
    let failed_seq = events
        .iter()
        .find(|event| matches!(event.kind, api::SessionEventKindView::RunFailed { .. }))
        .map(|event| event.cursor.seq)
        .expect("runFailed event");
    assert!(withdrawn.cursor.seq < failed_seq);
    let active = read_session_view(&api, &session_id)
        .await?
        .active_context
        .entries;
    assert!(
        active
            .iter()
            .all(|entry| !input.contains(&entry.id) && entry.content.media_handle.is_none()),
        "the image is no longer in the active context"
    );

    // So the session simply continues, with no repair.
    let next = start_text_run(&api, &session_id, "Reply with the single word: continued").await?;
    let next = wait_for_terminal_run(&api, &session_id, next.id.as_str()).await?;
    assert_eq!(next.status, api::RunStatus::Completed, "{next:?}");

    // Replacing an active entry in place by id, here the message just sent,
    // keeps its id and is a no-op when repeated.
    let message = read_session_view(&api, &session_id)
        .await?
        .active_context
        .entries
        .into_iter()
        .find(|entry| {
            matches!(
                &entry.source,
                Some(api::ContextEntrySourceView::RunInput { run_id, .. })
                    if run_id.as_str() == next.id.as_str()
            )
        })
        .expect("the follow-up message in active context");
    let placeholder = "[removed by operator]".to_owned();
    let replace = api::ContextReplaceParams {
        session_id: session_id.as_str().to_owned(),
        entries: vec![api::ContextReplaceEntry {
            entry_id: message.id.clone(),
            item: InputItem::Text {
                provenance_ref: None,
                origin: None,
                text: placeholder.clone(),
            },
        }],
    };
    let replaced = api.replace_context(replace.clone()).await?;
    assert_eq!(
        replaced.results,
        vec![api::ContextReplaceResult {
            entry_id: message.id.clone(),
            status: api::ContextReplaceStatus::Replaced,
            failure: None,
        }]
    );
    let entry = read_session_view(&api, &session_id)
        .await?
        .active_context
        .entries
        .into_iter()
        .find(|entry| entry.id == message.id)
        .expect("replaced entry keeps its id");
    assert_eq!(entry.text.as_deref(), Some(placeholder.as_str()));
    let retried = api.replace_context(replace).await?;
    assert_eq!(
        retried.results[0].status,
        api::ContextReplaceStatus::Unchanged
    );
    assert_eq!(retried.context_revision, replaced.context_revision);
    Ok(())
}

/// The model catalog's refusals on the production wiring. None of these runs
/// reach a provider: each is refused, or only opens a session.
mod model_catalog_live {
    use super::*;
    use support::live::{catalog_with, run_with_catalog_runtimes};

    fn openai(model: &str) -> api::ModelConfig {
        api::ModelConfig {
            provider_id: "openai".to_owned(),
            api_kind: "openai:responses".to_owned(),
            model: model.to_owned(),
        }
    }

    fn start(session_id: &SessionId, model: Option<api::ModelConfig>) -> SessionStartParams {
        SessionStartParams {
            engine: None,
            access: None,
            metadata: Default::default(),
            session_id: Some(session_id.as_str().to_owned()),
            display_name: None,
            config: Some(
                SessionConfig {
                    model,
                    ..SessionConfig::default()
                }
                .into(),
            ),
            profile: None,
            delete_after_close_ms: None,
            integration: None,
        }
    }

    fn text_run(session_id: &SessionId, model: Option<api::ModelConfig>) -> RunStartParams {
        RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "Reply with the word one.".to_owned(),
                }],
            },
            config: model.map(|model| api::RunStartConfig {
                model: Some(model),
                ..Default::default()
            }),
        }
    }

    fn new_session_id() -> SessionId {
        SessionId::new(format!("catalog_live_{}", uuid::Uuid::new_v4().simple()))
    }

    fn assert_refused(error: api::AgentApiError, cause: api::ModelRefusalCause) {
        assert_eq!(error.kind, AgentApiErrorKind::ModelNotAllowed, "{error:?}");
        assert_eq!(
            error.model_refusal.as_ref().map(|refusal| refusal.cause),
            Some(cause),
            "{error:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
    async fn temporal_live_session_start_refuses_a_denied_model() -> anyhow::Result<()> {
        let _lock = LIVE_TEST_LOCK.lock().await;
        let _ = dotenvy::dotenv();
        require_storage_live_env()?;
        let catalog = catalog_with(
            "version: 1\nproviders:\n  openai:\n    models:\n      gpt-6-sol: { visibility: denied, reason: \"Retired here.\" }\n",
        );

        run_with_catalog_runtimes(catalog.clone(), catalog, |api, _client, _| async move {
            let session_id = new_session_id();
            let error = api
                .start_session(start(&session_id, Some(openai("gpt-6-sol"))))
                .await
                .expect_err("a denied model opens no session");
            assert_refused(error.clone(), api::ModelRefusalCause::Denied);
            assert_eq!(
                error
                    .model_refusal
                    .and_then(|refusal| refusal.reason)
                    .as_deref(),
                Some("Retired here.")
            );
            let missing = api
                .read_session(SessionReadParams {
                    session_id: session_id.as_str().to_owned(),
                    run_limit: None,
                })
                .await
                .expect_err("no session was created");
            assert_eq!(missing.kind, AgentApiErrorKind::NotFound);
            Ok(Vec::new())
        })
        .await
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
    async fn temporal_live_run_override_outside_the_allow_list_is_refused() -> anyhow::Result<()> {
        let _lock = LIVE_TEST_LOCK.lock().await;
        let _ = dotenvy::dotenv();
        require_storage_live_env()?;
        let catalog = catalog_with("version: 1\nproviders:\n  openai:\n    allow: [gpt-6-sol]\n");

        run_with_catalog_runtimes(catalog.clone(), catalog, |api, _client, _| async move {
            let session_id = new_session_id();
            api.start_session(start(&session_id, Some(openai("gpt-6-sol"))))
                .await?;
            let error = api
                .start_run(text_run(&session_id, Some(openai("gpt-6.1-terra"))))
                .await
                .expect_err("the run names a model outside the allow list");
            assert_refused(error, api::ModelRefusalCause::NotInAllowList);
            Ok(vec![session_id])
        })
        .await
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
    async fn temporal_live_a_session_whose_model_becomes_denied_fails_its_next_run()
    -> anyhow::Result<()> {
        let _lock = LIVE_TEST_LOCK.lock().await;
        let _ = dotenvy::dotenv();
        require_storage_live_env()?;
        // The gateway admitted the session under the old catalog; the worker
        // preparing its next run has the new one.
        let before = llm_catalog::ModelCatalog::builtin();
        let after = catalog_with("version: 1\nproviders:\n  openai:\n    deny: [gpt-6-*]\n");

        run_with_catalog_runtimes(before, after, |api, _client, _| async move {
            let session_id = new_session_id();
            api.start_session(start(&session_id, Some(openai("gpt-6-sol"))))
                .await?;
            let error = api
                .start_run(text_run(&session_id, None))
                .await
                .expect_err("run preparation refuses the model");
            assert_refused(error, api::ModelRefusalCause::InDenyList);
            // The session stays open and readable.
            let session = read_session_view(&api, &session_id).await?;
            assert_eq!(session.lifecycle_status, SessionLifecycleStatus::Open);
            Ok(vec![session_id])
        })
        .await
    }
}
