//! Live coverage for reported input capacity and model switching on the production
//! wiring: a universe's activities reach the same discovery cache as its gateway only
//! through `UniverseRuntime`, so other suites' workers resolve no capacity at all.

mod support;

use std::{env, sync::Arc, time::Duration};

use api::{
    AccessScope, AgentApiService, InputItem, ModelConfig, RunStartConfig, RunStartParams,
    RunStartSource, RunStatus, SessionConfig, SessionStartParams,
};
use harness::SessionId;
use support::live::{
    LIVE_TEST_LOCK, read_session_view, require_storage_live_env, start_text_run,
    wait_for_terminal_run_with_timeout,
};
use temporal_runtime::{
    DeploymentStores, UniverseRuntime,
    gateway::request_context::{RequestContext, with_request_context},
    worker::{WorkerActivities, sessions_worker, worker_runtime},
};
use temporal_workflow::{AgentSessionWorkflow, TemporalConnectionConfig, connect_temporal};
use temporalio_client::WorkflowTerminateOptions;

const RUN_BUDGET: Duration = Duration::from_secs(120);

/// A session on the Anthropic route learns its capacity from the provider's model list
/// when a run is prepared, with nothing declared but the provider and its key. A run can then name another model on
/// the route, and the next one go back to the session's own.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, Postgres, Temporal, and ANTHROPIC_API_KEY (costs real money)"]
async fn temporal_live_anthropic_run_learns_capacity_and_switches_models() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    anyhow::ensure!(
        env::var("ANTHROPIC_API_KEY").is_ok_and(|key| !key.trim().is_empty()),
        "ANTHROPIC_API_KEY must be set"
    );

    let task_queue = format!("lightspeed-agent-live-{}", uuid::Uuid::new_v4().simple());
    let runtime = worker_runtime()?;
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let universes = Arc::new(UniverseRuntime::new(
        client.clone(),
        task_queue.clone(),
        None,
        DeploymentStores::from_env().await?,
    )?);
    let activities = WorkerActivities::with_runtime(universes.clone());
    let mut worker = sessions_worker(&runtime, client.clone(), task_queue, activities)?;
    let shutdown_worker = worker.shutdown_handle();
    let worker_future = async { worker.run().await.map_err(anyhow::Error::from) };
    tokio::pin!(worker_future);

    let universe_id = uuid::Uuid::new_v4();
    let session_id = SessionId::new(format!("run_capacity_{}", uuid::Uuid::new_v4().simple()));
    let session_model = |model: &str| ModelConfig {
        provider_id: "anthropic".to_owned(),
        api_kind: "anthropic:messages".to_owned(),
        model: model.to_owned(),
    };

    let client_future = with_request_context(
        RequestContext::local(AccessScope::Universe { universe_id }),
        async {
            store_pg::create_universe(universes.stores().pool(), universe_id).await?;
            let api = universes.state_for(universe_id).await?.api.clone();
            support::live::provide_model_through_live_tests_vault(
                &client,
                universe_id,
                "anthropic",
            )
            .await?;
            api.start_session(SessionStartParams {
                engine: None,
                access: None,
                metadata: Default::default(),
                session_id: Some(session_id.as_str().to_owned()),
                display_name: None,
                config: Some(
                    SessionConfig {
                        model: Some(session_model(
                            &env::var("ANTHROPIC_LIVE_MODEL")
                                .unwrap_or_else(|_| "claude-opus-5".to_owned()),
                        )),
                        ..SessionConfig::default()
                    }
                    .into(),
                ),
                profile: None,
                delete_after_close_ms: None,
                integration: None,
            })
            .await?;

            let first = start_text_run(&api, &session_id, "Reply with the word one.").await?;
            let first =
                wait_for_terminal_run_with_timeout(&api, &session_id, &first.id, RUN_BUDGET)
                    .await?;
            assert_eq!(first.status, RunStatus::Completed);
            let reported = read_session_view(&api, &session_id)
                .await?
                .active_context
                .compaction
                .expect("an open session reports compaction")
                .input_limit_tokens;
            assert!(
                reported.is_some_and(|limit| limit > 0),
                "the run should carry what the provider reported, got {reported:?}"
            );

            let other = api
                .start_run(RunStartParams {
                    notify_on_terminal: None,
                    submission_id: None,
                    session_id: session_id.as_str().to_owned(),
                    source: RunStartSource::Input {
                        items: vec![InputItem::Text {
                            provenance_ref: None,
                            origin: None,
                            text: "Reply with the word two.".to_owned(),
                        }],
                    },
                    config: Some(RunStartConfig {
                        model: Some(session_model("claude-sonnet-5-5")),
                        ..RunStartConfig::default()
                    }),
                })
                .await?
                .run;
            let other =
                wait_for_terminal_run_with_timeout(&api, &session_id, &other.id, RUN_BUDGET)
                    .await?;
            assert_eq!(other.status, RunStatus::Completed);

            let back = start_text_run(&api, &session_id, "Reply with the word three.").await?;
            let back =
                wait_for_terminal_run_with_timeout(&api, &session_id, &back.id, RUN_BUDGET).await?;
            assert_eq!(back.status, RunStatus::Completed);
            anyhow::Ok(())
        },
    );
    tokio::pin!(client_future);

    let client_result = tokio::select! {
        worker_result = worker_future.as_mut() => {
            return match worker_result {
                Ok(()) => Err(anyhow::anyhow!("Temporal worker stopped before the live test completed")),
                Err(error) => Err(error.context("Temporal worker failed")),
            };
        }
        client_result = client_future.as_mut() => client_result,
    };

    let workflow_id = temporal_workflow::compose_workflow_id(universe_id, &session_id);
    let _ = client
        .get_workflow_handle::<AgentSessionWorkflow>(workflow_id)
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("run capacity live test cleanup")
                .build(),
        )
        .await;
    shutdown_worker();
    tokio::time::timeout(Duration::from_secs(10), worker_future.as_mut())
        .await
        .map_err(|_| anyhow::anyhow!("Temporal worker did not shut down within 10 seconds"))??;
    client_result
}

/// OpenAI's model list reports no limits: a run on it learns its input capacity
/// from the built-in model catalog when it is prepared.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra, Postgres, Temporal, and OPENAI_API_KEY (costs real money)"]
async fn temporal_live_openai_run_learns_capacity_from_the_catalog() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    anyhow::ensure!(
        env::var("OPENAI_API_KEY").is_ok_and(|key| !key.trim().is_empty()),
        "OPENAI_API_KEY must be set"
    );
    let model = support::live::openai_live_model();
    let catalog = llm_catalog::ModelCatalog::builtin();
    let expected = catalog
        .resolve(&model.provider_id, &model.model, None)
        .input_limit_tokens();
    anyhow::ensure!(
        expected.is_some(),
        "the built-in model catalog must give {} an input limit",
        model.model
    );

    support::live::run_with_catalog_runtimes(
        catalog.clone(),
        catalog,
        |api, client, universe_id| async move {
            support::live::provide_model_through_live_tests_vault(
                &client,
                universe_id,
                &model.provider_id,
            )
            .await?;
            let session_id =
                SessionId::new(format!("run_capacity_{}", uuid::Uuid::new_v4().simple()));
            api.start_session(SessionStartParams {
                engine: None,
                access: None,
                metadata: Default::default(),
                session_id: Some(session_id.as_str().to_owned()),
                display_name: None,
                config: Some(
                    SessionConfig {
                        model: Some(api_projection::model_to_api(&model)),
                        ..SessionConfig::default()
                    }
                    .into(),
                ),
                profile: None,
                delete_after_close_ms: None,
                integration: None,
            })
            .await?;

            let run = start_text_run(&api, &session_id, "Reply with the word one.").await?;
            let run =
                wait_for_terminal_run_with_timeout(&api, &session_id, &run.id, RUN_BUDGET).await?;
            assert_eq!(run.status, RunStatus::Completed);
            let recorded = read_session_view(&api, &session_id)
                .await?
                .active_context
                .compaction
                .expect("an open session reports compaction")
                .input_limit_tokens;
            assert_eq!(
                recorded, expected,
                "the run should carry the catalog's limit"
            );
            Ok(vec![session_id])
        },
    )
    .await
}
