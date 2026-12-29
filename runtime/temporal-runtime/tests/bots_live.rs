//! Bots live proof: the bot controller, trigger fires, admission, and
//! the `bots/*` service against the local Temporal + PostgreSQL stack, with
//! a fake LLM for the mechanics and one real-model scenario for the resolve
//! round trip.
//!
//! Run serially against the local stack:
//!
//! ```bash
//! source scripts/dev/env.sh
//! cargo test -p temporal-runtime --test bots_live -- --ignored --test-threads=1
//! ```

mod support;

use api::VaultApiService as _;
use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use temporalio_client::WorkflowExecutionStatus;

use api::{
    AgentApiService, AgentProfileInput, BotBreaker, BotCloseParams, BotCoalescePolicy,
    BotControllerStatus, BotCreateParams, BotDeleteParams, BotDocument, BotEventAdmitParams,
    BotEventInput, BotEventListParams, BotEventOutcome, BotEventView, BotId, BotInput,
    BotPutParams, BotReadParams, BotSessionRotateParams, BotSetupStatus, BotStateReadParams,
    BotTriggerDeleteParams, BotTriggerDocument, BotTriggerId, BotTriggerInput, BotTriggerPutParams,
    BotTriggerSpec, ProfileCreateParams, ProfileDocument, ProfileId, SessionLifecycleStatus,
    SessionReadParams, WebhookVerification,
};
use bots::ids::{bot_controller_workflow_id, bot_main_session_id, bot_schedule_id};
use harness::{CoreAgentLlm, CoreAgentTools, storage::BlobStore};
use support::live::{
    LIVE_TEST_LOCK, live_universe_id, require_openai_live_env, require_storage_live_env,
};
use temporal_runtime::{
    config::TaskQueues,
    gateway::GatewayAgentApi,
    pg_store_from_env,
    worker::{
        ActivityState, BotWorkerActivities, FakeLlm, FakeTools, WorkerActivities, bots_worker,
        worker_runtime,
    },
};
use temporal_workflow::{TemporalConnectionConfig, connect_temporal};
use temporalio_client::{Client, WorkflowDescribeOptions, WorkflowTerminateOptions};

const WAIT: Duration = Duration::from_secs(90);

enum Llm {
    Fake,
    Real,
}

/// Run the sessions worker (fake or real LLM), the bots worker, and the
/// in-process service over one random deployment queue prefix.
async fn run_bots_live<F, Fut>(llm: Llm, body: F) -> anyhow::Result<()>
where
    F: FnOnce(Arc<GatewayAgentApi>, Client) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    require_storage_live_env()?;
    let _guard = LIVE_TEST_LOCK.lock().await;
    let universe = live_universe_id()?;
    let store = pg_store_from_env().await?;
    support::live::seed_agent_default(&store, &support::live::openai_live_model()).await?;
    let queues = TaskQueues::derived_from(format!(
        "lightspeed-bots-live-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let runtime = worker_runtime()?;
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;

    let builder = GatewayAgentApi::builder(client.clone(), store.clone())
        .with_task_queue(queues.sessions.clone())
        .with_bot_task_queue(queues.bots.clone());
    let activity_state = match llm {
        Llm::Fake => {
            let blobs: Arc<dyn BlobStore> = store.clone();
            let llm =
                Arc::new(FakeLlm::new(blobs.clone()).with_tool_rounds(0)) as Arc<dyn CoreAgentLlm>;
            let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
            ActivityState::from_pg_store(store.clone(), llm, tools)
        }
        Llm::Real => ActivityState::from_pg_store_with_default_runtime(store.clone())?,
    };
    let api = Arc::new(builder.build());

    let mut sessions_worker = support::live::SessionsWorkers::new(
        &runtime,
        client.clone(),
        queues.sessions.clone(),
        WorkerActivities::for_universe(universe, activity_state),
    )?;
    let mut bots = bots_worker(
        &runtime,
        client.clone(),
        queues.bots.clone(),
        BotWorkerActivities::for_universe(universe, api.clone()),
    )?;
    let shutdown_sessions = sessions_worker.shutdown_handle();
    let shutdown_bots = bots.shutdown_handle();
    let workers = async {
        tokio::try_join!(sessions_worker.run(), async {
            bots.run().await.map_err(anyhow::Error::from)
        })
        .map(|_| ())
    };
    tokio::pin!(workers);
    let real_model = matches!(llm, Llm::Real);
    let body_api = api.clone();
    let body_client = client.clone();
    let body = temporal_runtime::gateway::request_context::with_request_context(
        support::live::local_request_context().await?,
        async move {
            // The real model's provider and key come from a vault attached to
            // the universe, never from the runtime's environment.
            if real_model {
                support::live::provide_model_through_live_tests_vault(
                    &body_client,
                    universe,
                    "openai",
                )
                .await?;
            }
            body(body_api, body_client).await
        },
    );
    tokio::pin!(body);
    let result = tokio::select! {
        workers_result = workers.as_mut() => Err(anyhow::anyhow!("workers stopped early: {workers_result:?}")),
        body_result = support::live::bounded_live_test("bots_live", support::live::LIVE_TEST_BUDGET, body.as_mut()) => body_result,
    };
    shutdown_sessions();
    shutdown_bots();
    let shutdown_result = support::live::bounded_live_test(
        "worker shutdown",
        Duration::from_secs(10),
        workers.as_mut(),
    )
    .await;
    result.and(shutdown_result)
}

fn unique(prefix: &str) -> String {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}-{}", &suffix[..12])
}

async fn create_profile(api: &GatewayAgentApi, instructions: &str) -> anyhow::Result<ProfileId> {
    let profile_id = ProfileId::new(unique("bots-live"));
    api.create_profile(ProfileCreateParams {
        profile: AgentProfileInput {
            profile_id: profile_id.clone(),
            display_name: Some("bots live".to_owned()),
            description: None,
            document: ProfileDocument {
                config: api::AgentConfig {
                    instructions: Some(instructions.to_owned()),
                    ..Default::default()
                },
                ..ProfileDocument::default()
            },
        },
    })
    .await?;
    Ok(profile_id)
}

fn bot_document(profile_id: &ProfileId) -> BotDocument {
    BotDocument {
        display_name: Some("Live bot".to_owned()),
        description: Some("bots live test".to_owned()),
        profile_id: profile_id.clone(),
        brief: Some("Acknowledge every event briefly.".to_owned()),
        runs_per_day: None,
        breaker: None,
        routed_session_close_after_ms: None,
        self_config: false,
        emit: false,
        enabled: true,
    }
}

async fn create_bot(
    api: &GatewayAgentApi,
    profile_id: &ProfileId,
    edit: impl FnOnce(&mut BotDocument),
    triggers: Vec<BotTriggerInput>,
) -> anyhow::Result<BotId> {
    let bot_id = BotId::new(unique("live"));
    let mut document = bot_document(profile_id);
    edit(&mut document);
    api.create_bot(BotCreateParams {
        bot: BotInput {
            bot_id: bot_id.clone(),
            document,
        },
        triggers,
    })
    .await?;
    Ok(bot_id)
}

fn manual_event(summary: &str) -> BotEventInput {
    BotEventInput {
        kind: "test.ping".to_owned(),
        summary: summary.to_owned(),
        data: Some(serde_json::json!({ "note": summary })),
        headers: Default::default(),
        event_id: None,
        occurred_at_ms: None,
        correlation_id: None,
        links: Vec::new(),
    }
}

async fn list_events(api: &GatewayAgentApi, bot_id: &BotId) -> anyhow::Result<Vec<BotEventView>> {
    Ok(api
        .list_bot_events(BotEventListParams {
            bot_id: bot_id.clone(),
            limit: Some(50),
            cursor: None,
        })
        .await?
        .events)
}

/// Wait until every event of the bot has an outcome.
async fn wait_for_outcomes(
    api: &GatewayAgentApi,
    bot_id: &BotId,
    expected: usize,
) -> anyhow::Result<Vec<BotEventView>> {
    let started = Instant::now();
    loop {
        let events = list_events(api, bot_id).await?;
        let resolved = events
            .iter()
            .filter(|event| event.outcome.is_some())
            .count();
        if events.len() >= expected && resolved >= expected {
            return Ok(events);
        }
        if started.elapsed() > WAIT {
            let state = api
                .read_bot_state(BotStateReadParams {
                    bot_id: bot_id.clone(),
                })
                .await?
                .state;
            anyhow::bail!(
                "timed out waiting for {expected} outcomes on bot {bot_id}; state: {state:#?}; events: {events:#?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn wait_for_controller<F>(
    api: &GatewayAgentApi,
    bot_id: &BotId,
    predicate: F,
) -> anyhow::Result<Option<api::BotControllerSnapshot>>
where
    F: Fn(Option<&api::BotControllerSnapshot>) -> bool,
{
    let started = Instant::now();
    loop {
        let state = api
            .read_bot_state(BotStateReadParams {
                bot_id: bot_id.clone(),
            })
            .await?
            .state;
        if predicate(state.controller.as_ref()) {
            return Ok(state.controller);
        }
        if started.elapsed() > WAIT {
            anyhow::bail!("timed out waiting for bot {bot_id} controller state; last: {state:#?}");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Wait until the bot's controller shows `applied` and has nothing in
/// flight: no activity pending and no workflow task scheduled. A test that
/// ends right after a configuration change waits for this, or the session
/// reconcile the change caused is still talking to the session worker when
/// the workers shut down.
async fn wait_for_controller_settled<F>(
    api: &GatewayAgentApi,
    client: &Client,
    bot_id: &BotId,
    applied: F,
) -> anyhow::Result<()>
where
    F: Fn(&api::BotControllerSnapshot) -> bool,
{
    wait_for_controller(api, bot_id, |controller| controller.is_some_and(&applied)).await?;
    let handle = client.get_workflow_handle::<temporal_workflow::BotControllerWorkflow>(
        bot_controller_workflow_id(live_universe_id()?, bot_id),
    );
    let started = Instant::now();
    loop {
        let description = handle
            .describe(WorkflowDescribeOptions::default())
            .await?
            .raw_description;
        if description.pending_activities.is_empty() && description.pending_workflow_task.is_none()
        {
            return Ok(());
        }
        if started.elapsed() > WAIT {
            anyhow::bail!(
                "bot {bot_id} controller never settled: {} pending activities",
                description.pending_activities.len()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local Temporal + PostgreSQL stack (source scripts/dev/env.sh)"]
async fn bots_live_manual_event_runs_and_records_outcome() -> anyhow::Result<()> {
    run_bots_live(Llm::Fake, |api, _client| async move {
        let profile_id = create_profile(&api, "You are a live-test bot.").await?;
        let bot_id = create_bot(&api, &profile_id, |_| {}, Vec::new()).await?;

        let admitted = api
            .admit_bot_event(BotEventAdmitParams {
                bot_id: bot_id.clone(),
                event: manual_event("first ping"),
            })
            .await?;
        assert_eq!(admitted.event.seq, 1);
        assert!(!admitted.duplicate);

        let events = wait_for_outcomes(&api, &bot_id, 1).await?;
        let event = &events[0];
        // The fake model never calls bot_event_resolve, so the delivery ends
        // unresolved — with the run that handled it recorded on the row.
        assert_eq!(event.outcome, Some(BotEventOutcome::Unresolved));
        assert!(event.run_id.is_some(), "{event:#?}");

        let snapshot = wait_for_controller(&api, &bot_id, |controller| {
            controller.is_some_and(|snapshot| snapshot.recent_deliveries.len() == 1)
        })
        .await?
        .expect("controller running");
        assert_eq!(snapshot.runs_today, 1);
        assert_eq!(snapshot.recent_deliveries[0].seqs, vec![1]);
        assert_eq!(snapshot.controller_status, BotControllerStatus::Idle);

        let main_session = bot_main_session_id(&bot_id, 1);
        let session = api
            .read_session(SessionReadParams {
                session_id: main_session.clone(),
                run_limit: None,
            })
            .await?
            .session;
        assert_eq!(session.lifecycle_status, SessionLifecycleStatus::Open);
        assert_eq!(session.activity, api::SessionActivity::Idle);
        assert!(
            session.active_tools.tools.iter().any(|tool| {
                tool.tool_id == "bot_event_resolve"
                    || tool.tool_id == "lightspeed.bots.event.resolve.v1"
            }),
            "bot tools declared: {:?}",
            session
                .active_tools
                .tools
                .iter()
                .map(|tool| tool.tool_id.clone())
                .collect::<Vec<_>>()
        );

        // A duplicate admission keeps #N and wakes the controller again.
        let duplicate = api
            .admit_bot_event(BotEventAdmitParams {
                bot_id: bot_id.clone(),
                event: BotEventInput {
                    event_id: Some(admitted.event.event_id.clone()),
                    ..manual_event("first ping again")
                },
            })
            .await?;
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.event.seq, 1);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local Temporal + PostgreSQL stack (source scripts/dev/env.sh)"]
async fn bots_live_reset_main_recovers_a_missing_session_row() -> anyhow::Result<()> {
    run_bots_live(Llm::Fake, |api, client| async move {
        let profile_id = create_profile(&api, "You are a live-test bot.").await?;
        let bot_id = create_bot(&api, &profile_id, |_| {}, Vec::new()).await?;
        let first = bot_main_session_id(&bot_id, 1);
        wait_for_controller_settled(&api, &client, &bot_id, |controller| {
            controller.setup_status == BotSetupStatus::Ready && controller.main_session_id == first
        })
        .await?;

        // Leave the original Temporal workflow running while removing its
        // projection, as can happen when local database state is reset.
        let store = pg_store_from_env().await?;
        let deleted =
            sqlx::query("DELETE FROM sessions WHERE universe_id = $1 AND session_id = $2")
                .bind(live_universe_id()?)
                .bind(&first)
                .execute(store.pool())
                .await?;
        assert_eq!(deleted.rows_affected(), 1);

        assert!(
            api.rotate_bot_session(BotSessionRotateParams {
                bot_id: bot_id.clone(),
                session_id: first.clone(),
            })
            .await?
            .accepted
        );
        let second = bot_main_session_id(&bot_id, 2);
        wait_for_controller_settled(&api, &client, &bot_id, |controller| {
            controller.setup_status == BotSetupStatus::Ready && controller.main_session_id == second
        })
        .await?;
        let session = api
            .read_session(SessionReadParams {
                session_id: second,
                run_limit: None,
            })
            .await?
            .session;
        assert_eq!(session.lifecycle_status, SessionLifecycleStatus::Open);
        assert_eq!(session.activity, api::SessionActivity::Idle);
        let first_workflow = client.get_workflow_handle::<temporal_workflow::AgentSessionWorkflow>(
            temporal_workflow::compose_workflow_id(
                live_universe_id()?,
                &harness::session::SessionId::new(first),
            ),
        );
        assert_ne!(
            first_workflow
                .describe(WorkflowDescribeOptions::default())
                .await?
                .status(),
            WorkflowExecutionStatus::Running
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local Temporal + PostgreSQL stack (source scripts/dev/env.sh)"]
async fn bots_live_hmac_webhook_verifies_without_a_caller() -> anyhow::Result<()> {
    run_bots_live(Llm::Fake, |api, _client| async move {
        let profile_id = create_profile(&api, "You are a live-test bot.").await?;
        let secret = format!("signing-{}", uuid::Uuid::new_v4().simple());
        let credential_id = api
            .create_credential(api::CredentialCreateParams {
                vault: api.universe_id().to_string(),
                credential_id: None,
                provider_id: None,
                exposure: api::CredentialExposure::Retrievable,
                secret: secret.clone(),
                display_name: Some("Webhook signing secret".to_owned()),
                subject_hint: None,
                scopes: Vec::new(),
                audience: None,
                expires_at_ms: None,
                metadata: None,
                oauth: None,
            })
            .await?
            .credential
            .credential_id;
        let trigger_id = BotTriggerId::new("signed");
        let bot_id = create_bot(
            &api,
            &profile_id,
            |_| {},
            vec![BotTriggerInput {
                trigger_id: trigger_id.clone(),
                document: BotTriggerDocument {
                    spec: BotTriggerSpec::Webhook {
                        verification: WebhookVerification::HmacSha256 {
                            credential_id,
                            header: "x-signature".to_owned(),
                            prefix: Some("sha256=".to_owned()),
                            audience: None,
                        },
                        preset: None,
                    },
                    filter: None,
                    route: None,
                    coalesce: None,
                    deliver: None,
                    session_close_after_ms: None,
                    enabled: true,
                },
            }],
        )
        .await?;
        let ingest_path = api
            .read_bot_trigger_secrets(api::BotTriggerSecretsReadParams {
                bot_id: bot_id.clone(),
                trigger_id: trigger_id.clone(),
            })
            .await?
            .secrets
            .ingest_path
            .expect("webhook ingest path");
        let token = ingest_path.rsplit('/').next().expect("token").to_owned();
        // Reading or listing the trigger never discloses the URL token.
        let read = api
            .read_bot_trigger(api::BotTriggerReadParams {
                bot_id: bot_id.clone(),
                trigger_id: trigger_id.clone(),
            })
            .await?;
        let listed = api
            .list_bot_triggers(api::BotTriggerListParams {
                bot_id: bot_id.clone(),
            })
            .await?;
        for view in [
            serde_json::to_string(&read)?,
            serde_json::to_string(&listed)?,
        ] {
            assert!(!view.contains(&token), "trigger view holds the URL token");
            assert!(
                !view.contains("/ingress/webhooks/"),
                "trigger view holds the ingest path"
            );
        }

        // The public ingest route has no caller: run it outside the test's
        // request context, exactly as the HTTP edge does. The stored trigger,
        // not a caller, names the signing secret.
        let deliver = |signature: String| {
            let (api, bot_id, trigger_id, token) = (
                api.clone(),
                bot_id.clone(),
                trigger_id.clone(),
                token.clone(),
            );
            tokio::spawn(async move {
                let headers = [("x-signature".to_owned(), signature)]
                    .into_iter()
                    .collect();
                api.ingest_bot_webhook(
                    bot_id.as_str(),
                    trigger_id.as_str(),
                    &token,
                    headers,
                    br#"{"kind":"deploy"}"#,
                )
                .await
            })
        };
        let signed = format!(
            "sha256={}",
            bots::webhook::hmac_sha256_hex(&secret, br#"{"kind":"deploy"}"#)
        );
        let admitted = deliver(signed).await?;
        assert!(
            matches!(
                admitted,
                temporal_runtime::bots::hooks::WebhookIngestOutcome::Admitted { .. }
            ),
            "{admitted:?}"
        );
        let forged = deliver(format!(
            "sha256={}",
            bots::webhook::hmac_sha256_hex("not-the-secret", br#"{"kind":"deploy"}"#)
        ))
        .await?;
        assert!(
            !matches!(
                forged,
                temporal_runtime::bots::hooks::WebhookIngestOutcome::Admitted { .. }
                    | temporal_runtime::bots::hooks::WebhookIngestOutcome::SecretUnavailable { .. }
            ),
            "{forged:?}"
        );
        wait_for_outcomes(&api, &bot_id, 1).await?;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local Temporal + PostgreSQL stack (source scripts/dev/env.sh)"]
async fn bots_live_webhook_trigger_coalesces_events() -> anyhow::Result<()> {
    run_bots_live(Llm::Fake, |api, _client| async move {
        let profile_id = create_profile(&api, "You are a live-test bot.").await?;
        let trigger_id = BotTriggerId::new("hook");
        let bot_id = create_bot(
            &api,
            &profile_id,
            |_| {},
            vec![BotTriggerInput {
                trigger_id: trigger_id.clone(),
                document: BotTriggerDocument {
                    spec: BotTriggerSpec::Webhook {
                        verification: WebhookVerification::Token,
                        preset: None,
                    },
                    filter: Some("data.kind != 'noise'".to_owned()),
                    route: None,
                    coalesce: Some(BotCoalescePolicy {
                        debounce_ms: 500,
                        max_wait_ms: 3_000,
                        max_count: 10,
                    }),
                    deliver: None,
                    session_close_after_ms: None,
                    enabled: true,
                },
            }],
        )
        .await?;
        let ingest_path = api
            .read_bot_trigger_secrets(api::BotTriggerSecretsReadParams {
                bot_id: bot_id.clone(),
                trigger_id: trigger_id.clone(),
            })
            .await?
            .secrets
            .ingest_path
            .expect("webhook ingest path");
        let token = ingest_path.rsplit('/').next().expect("token").to_owned();

        for index in 0..3 {
            let body = serde_json::json!({ "kind": "deploy", "n": index }).to_string();
            let outcome = api
                .ingest_bot_webhook(
                    bot_id.as_str(),
                    trigger_id.as_str(),
                    &token,
                    Default::default(),
                    body.as_bytes(),
                )
                .await;
            assert!(
                matches!(
                    outcome,
                    temporal_runtime::bots::hooks::WebhookIngestOutcome::Admitted { .. }
                ),
                "{outcome:?}"
            );
        }
        // A filtered delivery stores nothing.
        let filtered = api
            .ingest_bot_webhook(
                bot_id.as_str(),
                trigger_id.as_str(),
                &token,
                Default::default(),
                br#"{"kind":"noise"}"#,
            )
            .await;
        assert!(
            matches!(
                filtered,
                temporal_runtime::bots::hooks::WebhookIngestOutcome::Filtered { .. }
            ),
            "{filtered:?}"
        );
        // A wrong token is indistinguishable from an unknown endpoint.
        let probe = api
            .ingest_bot_webhook(
                bot_id.as_str(),
                trigger_id.as_str(),
                "nope",
                Default::default(),
                br#"{"kind":"deploy"}"#,
            )
            .await;
        assert_eq!(
            probe,
            temporal_runtime::bots::hooks::WebhookIngestOutcome::UnknownEndpoint
        );

        let events = wait_for_outcomes(&api, &bot_id, 3).await?;
        assert_eq!(events.len(), 3, "the filtered event was never stored");
        let run_ids: std::collections::BTreeSet<_> = events
            .iter()
            .map(|event| event.run_id.clone().expect("run id"))
            .collect();
        assert_eq!(
            run_ids.len(),
            1,
            "coalesced into one delivery and one run: {events:#?}"
        );
        let snapshot = wait_for_controller(&api, &bot_id, |controller| {
            controller.is_some_and(|snapshot| snapshot.recent_deliveries.len() == 1)
        })
        .await?
        .expect("controller");
        assert_eq!(snapshot.runs_today, 1);
        assert_eq!(snapshot.recent_deliveries[0].seqs.len(), 3);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local Temporal + PostgreSQL stack (source scripts/dev/env.sh)"]
async fn bots_live_budget_parks_pending_events() -> anyhow::Result<()> {
    run_bots_live(Llm::Fake, |api, _client| async move {
        let profile_id = create_profile(&api, "You are a live-test bot.").await?;
        let bot_id = create_bot(
            &api,
            &profile_id,
            |document| document.runs_per_day = Some(1),
            Vec::new(),
        )
        .await?;
        for summary in ["one", "two"] {
            api.admit_bot_event(BotEventAdmitParams {
                bot_id: bot_id.clone(),
                event: manual_event(summary),
            })
            .await?;
        }
        let events = wait_for_outcomes(&api, &bot_id, 1).await?;
        let snapshot = wait_for_controller(&api, &bot_id, |controller| {
            controller.is_some_and(|snapshot| {
                snapshot.controller_status == BotControllerStatus::BudgetExhausted
            })
        })
        .await?
        .expect("controller");
        assert_eq!(snapshot.runs_today, 1);
        assert_eq!(snapshot.pending_deliveries, 1);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.outcome.is_none())
                .count(),
            1,
            "the second event stays pending: {events:#?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local Temporal + PostgreSQL stack (source scripts/dev/env.sh)"]
async fn bots_live_schedule_trigger_reconciles_temporal_schedule() -> anyhow::Result<()> {
    run_bots_live(Llm::Fake, |api, client| async move {
        let profile_id = create_profile(&api, "You are a live-test bot.").await?;
        let bot_id = create_bot(&api, &profile_id, |_| {}, Vec::new()).await?;
        let trigger_id = BotTriggerId::new("nightly");
        let trigger = api
            .put_bot_trigger(BotTriggerPutParams {
                bot_id: bot_id.clone(),
                trigger: BotTriggerInput {
                    trigger_id: trigger_id.clone(),
                    document: BotTriggerDocument {
                        spec: BotTriggerSpec::Schedule {
                            cron: Some("*/5 * * * *".to_owned()),
                            at_ms: None,
                            timezone: "UTC".to_owned(),
                            summary: "check the queue".to_owned(),
                        },
                        filter: None,
                        route: None,
                        coalesce: None,
                        deliver: None,
                        session_close_after_ms: None,
                        enabled: true,
                    },
                },
                expected_revision: None,
            })
            .await?
            .trigger;
        assert_eq!(trigger.revision, 1);

        let schedule_id = bot_schedule_id(live_universe_id()?, &bot_id, &trigger_id);
        let handle = client.get_schedule_handle(schedule_id.clone());
        let described = handle.describe(Default::default()).await?;
        assert!(!described.paused());
        assert!(
            !described.future_action_times().is_empty(),
            "cron schedule has upcoming fires"
        );

        // A manual trigger of the Schedule admits one schedule event.
        handle
            .trigger(
                temporalio_client::schedules::ScheduleOverlapPolicy::AllowAll,
                Default::default(),
            )
            .await?;
        let events = wait_for_outcomes(&api, &bot_id, 1).await?;
        assert_eq!(events[0].kind, "schedule");
        assert_eq!(events[0].trigger_id.as_ref(), Some(&trigger_id));

        // Disabling the bot pauses its schedules; deleting the trigger drops it.
        let bot = api
            .read_bot(BotReadParams {
                bot_id: bot_id.clone(),
            })
            .await?
            .bot;
        let mut document = bot.document.clone();
        document.enabled = false;
        api.put_bot(BotPutParams {
            bot: BotInput {
                bot_id: bot_id.clone(),
                document,
            },
            expected_revision: Some(bot.revision),
        })
        .await?;
        assert!(handle.describe(Default::default()).await?.paused());

        api.delete_bot_trigger(BotTriggerDeleteParams {
            bot_id: bot_id.clone(),
            trigger_id: trigger_id.clone(),
        })
        .await?;
        assert!(
            handle.describe(Default::default()).await.is_err(),
            "schedule deleted with the trigger"
        );
        // Disabling reconciles the main session; let it finish before the
        // workers stop.
        wait_for_controller_settled(&api, &client, &bot_id, |controller| !controller.enabled)
            .await?;
        Ok(())
    })
    .await
}

/// As after an upgrade that deleted the trigger.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local Temporal + PostgreSQL stack (source scripts/dev/env.sh)"]
async fn bots_live_a_schedule_without_its_trigger_removes_itself() -> anyhow::Result<()> {
    run_bots_live(Llm::Fake, |api, client| async move {
        let profile_id = create_profile(&api, "You are a live-test bot.").await?;
        let bot_id = create_bot(&api, &profile_id, |_| {}, Vec::new()).await?;
        let trigger_id = BotTriggerId::new("feed");
        api.put_bot_trigger(BotTriggerPutParams {
            bot_id: bot_id.clone(),
            trigger: BotTriggerInput {
                trigger_id: trigger_id.clone(),
                document: BotTriggerDocument {
                    spec: BotTriggerSpec::Poll {
                        source: api::PollSource::Http {
                            url: "https://example.com/feed.json".to_owned(),
                            method: Default::default(),
                            headers: Default::default(),
                            auth: None,
                            body: None,
                        },
                        interval_ms: 3_600_000,
                        items: None,
                        cursor: api::PollCursorSpec::IdSet {
                            id: "id".to_owned(),
                        },
                    },
                    filter: None,
                    route: None,
                    coalesce: None,
                    deliver: None,
                    session_close_after_ms: None,
                    enabled: true,
                },
            },
            expected_revision: None,
        })
        .await?;
        let schedule_id = bot_schedule_id(live_universe_id()?, &bot_id, &trigger_id);
        let handle = client.get_schedule_handle(schedule_id);
        handle.describe(Default::default()).await?;

        let store = pg_store_from_env().await?;
        sqlx::query("DELETE FROM bot_triggers WHERE universe_id = $1 AND bot_id = $2")
            .bind(live_universe_id()?)
            .bind(bot_id.as_str())
            .execute(store.pool())
            .await?;
        handle
            .trigger(
                temporalio_client::schedules::ScheduleOverlapPolicy::AllowAll,
                Default::default(),
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(20), async {
            while handle.describe(Default::default()).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await?;
        // Let the main session finish starting before the workers stop.
        wait_for_controller_settled(&api, &client, &bot_id, |controller| {
            controller.setup_status == BotSetupStatus::Ready
        })
        .await?;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local Temporal + PostgreSQL stack (source scripts/dev/env.sh)"]
async fn bots_live_close_and_delete_preserve_history_and_recreate() -> anyhow::Result<()> {
    run_bots_live(Llm::Fake, |api, _client| async move {
        let profile_id = create_profile(&api, "You are a live-test bot.").await?;
        let bot_id = create_bot(&api, &profile_id, |_| {}, Vec::new()).await?;
        api.admit_bot_event(BotEventAdmitParams {
            bot_id: bot_id.clone(),
            event: manual_event("before close"),
        })
        .await?;
        wait_for_outcomes(&api, &bot_id, 1).await?;
        let main_session = bot_main_session_id(&bot_id, 1);

        let closed = api
            .close_bot(BotCloseParams {
                bot_id: bot_id.clone(),
            })
            .await?
            .bot;
        assert!(closed.closed_at_ms.is_some());
        assert!(!closed.document.enabled);

        // The controller tears down and completes: the query stops answering.
        wait_for_controller(&api, &bot_id, |controller| {
            controller.is_none()
                || controller.is_some_and(|snapshot| {
                    snapshot.controller_status == BotControllerStatus::Closed
                })
        })
        .await?;
        let started = Instant::now();
        loop {
            let bot = api
                .read_bot(BotReadParams {
                    bot_id: bot_id.clone(),
                })
                .await?
                .bot;
            if bot.closed_sessions.contains(&main_session) {
                break;
            }
            if started.elapsed() > WAIT {
                anyhow::bail!("closed sessions never recorded: {bot:#?}");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let session = api
            .read_session(SessionReadParams {
                session_id: main_session.clone(),
                run_limit: None,
            })
            .await?
            .session;
        assert_eq!(session.lifecycle_status, SessionLifecycleStatus::Closed);

        // Events admitted after close are refused on the row.
        let refused = api
            .admit_bot_event(BotEventAdmitParams {
                bot_id: bot_id.clone(),
                event: manual_event("after close"),
            })
            .await;
        assert!(refused.is_err(), "closed bots refuse events");

        // Bot sessions are shared with their universe.
        assert_eq!(session.access.visibility, api::Visibility::Universe);
        let deleted = api
            .delete_bot(BotDeleteParams {
                bot_id: bot_id.clone(),
            })
            .await?;
        assert!(deleted.deleted_sessions.is_empty());
        assert!(
            api.read_bot(BotReadParams {
                bot_id: bot_id.clone()
            })
            .await
            .is_err()
        );
        let retained = api
            .read_session(SessionReadParams {
                session_id: main_session.clone(),
                run_limit: None,
            })
            .await?
            .session;
        assert_eq!(retained.lifecycle_status, SessionLifecycleStatus::Closed);
        assert_eq!(retained.access.visibility, api::Visibility::Universe);
        api.create_bot(BotCreateParams {
            bot: BotInput {
                bot_id: bot_id.clone(),
                document: bot_document(&profile_id),
            },
            triggers: vec![],
        })
        .await?;
        api.admit_bot_event(BotEventAdmitParams {
            bot_id: bot_id.clone(),
            event: manual_event("new incarnation"),
        })
        .await?;
        wait_for_outcomes(&api, &bot_id, 1).await?;
        let successor = api
            .read_session(SessionReadParams {
                session_id: bot_main_session_id(&bot_id, 2),
                run_limit: None,
            })
            .await?
            .session;
        assert_ne!(successor.id, retained.id);
        api.delete_bot(BotDeleteParams { bot_id }).await?;
        Ok(())
    })
    .await
}

/// What a breaking release leaves behind, as a new Temporal namespace on the same
/// database would: an open main row with no workflow and no controller state. The
/// next event starts a controller past that row, and a bot delete still closes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local Temporal + PostgreSQL stack (source scripts/dev/env.sh)"]
async fn bots_live_controller_without_state_rolls_past_an_open_main_session() -> anyhow::Result<()>
{
    run_bots_live(Llm::Fake, |api, client| async move {
        let profile_id = create_profile(&api, "You are a live-test bot.").await?;
        let bot_id = create_bot(&api, &profile_id, |_| {}, Vec::new()).await?;
        api.admit_bot_event(BotEventAdmitParams {
            bot_id: bot_id.clone(),
            event: manual_event("before the release"),
        })
        .await?;
        wait_for_outcomes(&api, &bot_id, 1).await?;

        let universe = live_universe_id()?;
        let first = bot_main_session_id(&bot_id, 1);
        client
            .get_workflow_handle::<temporal_workflow::BotControllerWorkflow>(
                bot_controller_workflow_id(universe, &bot_id),
            )
            .terminate(WorkflowTerminateOptions::default())
            .await?;
        client
            .get_workflow_handle::<temporal_workflow::AgentSessionWorkflow>(
                temporal_workflow::compose_workflow_id(
                    universe,
                    &harness::session::SessionId::new(first.clone()),
                ),
            )
            .terminate(WorkflowTerminateOptions::default())
            .await?;

        api.admit_bot_event(BotEventAdmitParams {
            bot_id: bot_id.clone(),
            event: manual_event("after the release"),
        })
        .await?;
        let events = wait_for_outcomes(&api, &bot_id, 2).await?;
        assert!(
            events
                .iter()
                .all(|event| event.outcome == Some(BotEventOutcome::Unresolved)),
            "the second event reaches a run on the next generation: {events:#?}"
        );
        let successor = api
            .read_session(SessionReadParams {
                session_id: bot_main_session_id(&bot_id, 2),
                run_limit: None,
            })
            .await?
            .session;
        assert_eq!(successor.lifecycle_status, SessionLifecycleStatus::Open);
        assert_eq!(successor.activity, api::SessionActivity::Idle);

        api.delete_bot(BotDeleteParams { bot_id }).await?;
        let retained = api
            .read_session(SessionReadParams {
                session_id: first,
                run_limit: None,
            })
            .await?
            .session;
        assert_eq!(retained.lifecycle_status, SessionLifecycleStatus::Closed);
        Ok(())
    })
    .await
}

/// No lane is waiting when the main session's workflow goes away, so nothing notices
/// until the next event. That event must run on the next generation instead of failing,
/// as must every event after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local Temporal + PostgreSQL stack (source scripts/dev/env.sh)"]
async fn bots_live_dead_main_session_rolls_forward_with_no_lane_waiting() -> anyhow::Result<()> {
    run_bots_live(Llm::Fake, |api, client| async move {
        let profile_id = create_profile(&api, "You are a live-test bot.").await?;
        let bot_id = create_bot(&api, &profile_id, |_| {}, Vec::new()).await?;
        api.admit_bot_event(BotEventAdmitParams {
            bot_id: bot_id.clone(),
            event: manual_event("before the session died"),
        })
        .await?;
        wait_for_outcomes(&api, &bot_id, 1).await?;

        let first = bot_main_session_id(&bot_id, 1);
        client
            .get_workflow_handle::<temporal_workflow::AgentSessionWorkflow>(
                temporal_workflow::compose_workflow_id(
                    live_universe_id()?,
                    &harness::session::SessionId::new(first.clone()),
                ),
            )
            .terminate(WorkflowTerminateOptions::default())
            .await?;

        api.admit_bot_event(BotEventAdmitParams {
            bot_id: bot_id.clone(),
            event: manual_event("after the session died"),
        })
        .await?;
        let events = wait_for_outcomes(&api, &bot_id, 2).await?;
        assert!(
            events
                .iter()
                .all(|event| event.outcome == Some(BotEventOutcome::Unresolved)),
            "the second event reaches a run on the next generation: {events:#?}"
        );
        let second = bot_main_session_id(&bot_id, 2);
        wait_for_controller_settled(&api, &client, &bot_id, |controller| {
            controller.setup_status == BotSetupStatus::Ready && controller.main_session_id == second
        })
        .await?;

        let read = |session_id: String| {
            let api = api.clone();
            async move {
                anyhow::Ok(
                    api.read_session(SessionReadParams {
                        session_id,
                        run_limit: None,
                    })
                    .await?
                    .session,
                )
            }
        };
        let dead = read(first).await?;
        assert_eq!(dead.lifecycle_status, SessionLifecycleStatus::Closed);
        assert!(!dead.runs.is_empty(), "the old transcript stays readable");
        let second = read(second).await?;
        assert_eq!(second.lifecycle_status, SessionLifecycleStatus::Open);
        assert_eq!(second.activity, api::SessionActivity::Idle);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the local stack and OPENAI_API_KEY (costs real money)"]
async fn bots_live_real_model_resolves_delivery() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    require_openai_live_env()?;
    run_bots_live(Llm::Real, |api, _client| async move {
        let profile_id = create_profile(
            &api,
            "You are a bot in a live integration test. For every event delivered to you, call bot_event_resolve exactly once with outcome handled and a one-line summary, then stop.",
        )
        .await?;
        let bot_id = create_bot(
            &api,
            &profile_id,
            |document| {
                document.breaker = Some(BotBreaker {
                    fires: 100,
                    window_ms: 60_000,
                });
            },
            Vec::new(),
        )
        .await?;
        api.admit_bot_event(BotEventAdmitParams {
            bot_id: bot_id.clone(),
            event: manual_event("A customer asked whether the API supports webhooks."),
        })
        .await?;
        let events = wait_for_outcomes(&api, &bot_id, 1).await?;
        let event = &events[0];
        assert_eq!(
            event.outcome,
            Some(BotEventOutcome::Handled),
            "the model resolves the delivery: {event:#?}"
        );
        assert!(event.outcome_detail.is_some(), "summary recorded: {event:#?}");
        Ok(())
    })
    .await
}
