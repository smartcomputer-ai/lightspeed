#![allow(dead_code)]

use std::{
    env,
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use api::{
    AgentApiService, ContextEntryKindView, ContextMessageRoleView, InputItem, RunStartParams,
    RunStartSource, RunStatus, SessionLifecycleStatus, SessionReadParams,
};
use harness::{
    CoreAgentLlm, CoreAgentTools, ModelSelection, ProviderApiKind, SessionId, storage::BlobStore,
};
use temporal_runtime::{
    DeploymentStores, UniverseRuntime,
    gateway::{
        GatewayDeploymentApi,
        request_context::{RequestContext, with_request_context},
    },
    pg_store_from_env,
    worker::{
        ActivityState, AudioTranscoder, AudioTranscriber, FakeLlm, FakeRuntimeCounters, FakeTools,
        WorkerActivities, command_watch_worker, sessions_worker, worker_runtime,
    },
};
use temporal_workflow::{
    AgentAdmissionFailureKind, AgentSessionWorkflow, TemporalConnectionConfig, connect_temporal,
};
use temporalio_client::{Client, WorkflowQueryOptions, WorkflowTerminateOptions};
use temporalio_sdk::{Runtime, Worker};

pub static LIVE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The workers of a runtime with the `sessions` role: one for sessions and their work,
/// and one that waits for running commands and stops them.
pub struct SessionsWorkers {
    sessions: Worker,
    commands: Worker,
}

impl SessionsWorkers {
    pub fn new(
        runtime: &Runtime,
        client: Client,
        task_queue: String,
        activities: WorkerActivities,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            commands: command_watch_worker(
                runtime,
                client.clone(),
                &task_queue,
                activities.clone(),
            )?,
            sessions: sessions_worker(runtime, client, task_queue, activities)?,
        })
    }

    pub fn shutdown_handle(&self) -> impl Fn() + use<> {
        let sessions = self.sessions.shutdown_handle();
        let commands = self.commands.shutdown_handle();
        move || {
            sessions();
            commands();
        }
    }

    pub async fn run(&mut self) -> anyhow::Result<()> {
        tokio::try_join!(self.sessions.run(), self.commands.run())?;
        Ok(())
    }
}

/// Bound the entire client body, including API calls inside polling loops.
/// Keep worker polling outside this future so teardown still runs on timeout.
pub async fn bounded_live_test<T>(
    label: &str,
    budget: Duration,
    body: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(budget, body)
        .await
        .map_err(|_| anyhow::anyhow!("{label} exceeded its {budget:?} live-test budget"))?
}

pub const LIVE_TEST_BUDGET: Duration = Duration::from_secs(180);

/// Explicit test identity for direct in-process clients; never inherited by workers.
pub async fn local_request_context()
-> anyhow::Result<temporal_runtime::gateway::request_context::RequestContext> {
    local_request_context_for(api::AccessScope::Universe {
        universe_id: live_universe_id()?,
    })
    .await
}

pub async fn local_request_context_for(
    scope: api::AccessScope,
) -> anyhow::Result<temporal_runtime::gateway::request_context::RequestContext> {
    Ok(temporal_runtime::gateway::request_context::RequestContext::local(scope))
}

pub async fn run_with_live_worker<F, Fut>(
    activities: WorkerActivities,
    run_client: F,
) -> anyhow::Result<()>
where
    F: FnOnce(Client, String, SessionId) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    run_with_live_worker_builder(move |_, _| async move { Ok(activities) }, run_client).await
}

pub async fn run_with_live_worker_builder<B, BuildFut, F, Fut>(
    build_activities: B,
    run_client: F,
) -> anyhow::Result<()>
where
    B: FnOnce(Client, String) -> BuildFut,
    BuildFut: Future<Output = anyhow::Result<WorkerActivities>>,
    F: FnOnce(Client, String, SessionId) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    run_with_live_worker_builder_timeout(LIVE_TEST_BUDGET, build_activities, run_client).await
}

pub async fn run_with_live_worker_timeout<F, Fut>(
    budget: Duration,
    activities: WorkerActivities,
    run_client: F,
) -> anyhow::Result<()>
where
    F: FnOnce(Client, String, SessionId) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    run_with_live_worker_builder_timeout(
        budget,
        move |_, _| async move { Ok(activities) },
        run_client,
    )
    .await
}

async fn run_with_live_worker_builder_timeout<B, BuildFut, F, Fut>(
    budget: Duration,
    build_activities: B,
    run_client: F,
) -> anyhow::Result<()>
where
    B: FnOnce(Client, String) -> BuildFut,
    BuildFut: Future<Output = anyhow::Result<WorkerActivities>>,
    F: FnOnce(Client, String, SessionId) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let task_queue = format!("lightspeed-agent-live-{}", uuid::Uuid::new_v4().simple());
    let session_id = SessionId::new(format!("session_live_{}", uuid::Uuid::new_v4().simple()));

    let runtime = worker_runtime()?;
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let activities = build_activities(client.clone(), task_queue.clone()).await?;
    let mut worker =
        SessionsWorkers::new(&runtime, client.clone(), task_queue.clone(), activities)?;
    let shutdown_worker = worker.shutdown_handle();
    let worker_future = worker.run();
    tokio::pin!(worker_future);

    // A fixture may explicitly target a fresh universe. Preserve its request
    // authority on the client only; workers must install controller contexts.
    let context = match temporal_runtime::gateway::request_context::request_context() {
        Ok(context) => context,
        Err(_) => local_request_context().await?,
    };
    // Large client futures must not inflate the stack used to poll the worker.
    let client_future = temporal_runtime::gateway::request_context::with_request_context(
        context,
        Box::pin(run_client(client, task_queue, session_id)),
    );
    tokio::pin!(client_future);

    let client_result = tokio::select! {
        worker_result = worker_future.as_mut() => {
            return match worker_result {
                Ok(()) => Err(anyhow::anyhow!("Temporal worker stopped before the live test completed")),
                Err(error) => Err(error.context("Temporal worker failed")),
            };
        }
        client_result = bounded_live_test("session client", budget, client_future.as_mut()) => client_result,
    };

    shutdown_worker();
    let shutdown_result = bounded_live_test(
        "Temporal worker shutdown",
        Duration::from_secs(10),
        worker_future.as_mut(),
    )
    .await;
    client_result.and(shutdown_result)
}

/// Build a snapshot fixture through the same upload and commit paths as
/// public clients.
pub async fn upload_snapshot(
    api: &impl AgentApiService,
    files: Vec<vfs::InlineFile>,
) -> anyhow::Result<api::VfsSnapshotCommitResponse> {
    use base64::Engine as _;
    let uploaded = api
        .put_blobs(api::BlobPutParams {
            blobs: files
                .iter()
                .map(|file| api::BlobPutItem {
                    bytes_base64: base64::engine::general_purpose::STANDARD.encode(&file.bytes),
                })
                .collect(),
        })
        .await?
        .blobs;
    anyhow::ensure!(
        uploaded.len() == files.len(),
        "upload result count differs from file count"
    );
    let mut manifest = vfs::VfsSnapshotManifest::empty();
    for (file, uploaded) in files.into_iter().zip(uploaded) {
        let components = file.path.components();
        let Some((name, parents)) = components.split_last() else {
            anyhow::bail!("a file cannot be the root");
        };
        let mut folder = &mut manifest.root;
        for parent in parents {
            let entry = folder
                .entries
                .entry((*parent).to_owned())
                .or_insert_with(|| vfs::VfsEntry::Directory(vfs::VfsDirectory::default()));
            let vfs::VfsEntry::Directory(child) = entry else {
                anyhow::bail!("{} is below a file", file.path);
            };
            folder = child;
        }
        let stored = vfs::VfsFile {
            blob_ref: harness::BlobRef::parse(&uploaded.blob_ref)?,
            size_bytes: uploaded.bytes,
            media_type: file.media_type,
            executable: file.executable,
        };
        manifest.totals.files += 1;
        manifest.totals.bytes += stored.size_bytes;
        folder
            .entries
            .insert((*name).to_owned(), vfs::VfsEntry::File(stored));
    }
    Ok(api
        .commit_vfs_snapshot(api::VfsSnapshotCommitParams {
            manifest: serde_json::to_value(manifest)?,
        })
        .await?)
}

/// Universe used by live tests: the one bound by `LIGHTSPEED_PG_UNIVERSE_ID`.
pub fn live_universe_id() -> anyhow::Result<uuid::Uuid> {
    temporal_runtime::universe_id_from_env()
}

/// Temporal workflow handle for a session, addressed by the composed
/// `{universe_id}/{session_id}` workflow id.
pub fn live_workflow_handle(
    client: &Client,
    session_id: &SessionId,
) -> anyhow::Result<temporalio_client::WorkflowHandle<Client, AgentSessionWorkflow>> {
    let workflow_id = temporal_workflow::compose_workflow_id(live_universe_id()?, session_id);
    Ok(client.get_workflow_handle::<AgentSessionWorkflow>(workflow_id))
}

pub async fn fake_worker_activities() -> anyhow::Result<WorkerActivities> {
    Ok(WorkerActivities::for_universe(
        live_universe_id()?,
        fake_activity_state().await?,
    ))
}

pub async fn fake_worker_activities_with_tool_rounds(
    tool_rounds_before_final: usize,
) -> anyhow::Result<WorkerActivities> {
    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let llm = Arc::new(FakeLlm::new(blobs.clone()).with_tool_rounds(tool_rounds_before_final))
        as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
    Ok(WorkerActivities::for_universe(
        live_universe_id()?,
        ActivityState::from_pg_store(store, llm, tools),
    ))
}

pub async fn fake_worker_activities_with_parallel_tool_calls(
    parallel_tool_calls: usize,
    failing_call: Option<usize>,
) -> anyhow::Result<WorkerActivities> {
    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let mut llm = FakeLlm::new(blobs.clone()).with_parallel_tool_calls(parallel_tool_calls);
    if let Some(index) = failing_call {
        llm = llm.with_failing_parallel_call(index);
    }
    let llm = Arc::new(llm) as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
    Ok(WorkerActivities::for_universe(
        live_universe_id()?,
        ActivityState::from_pg_store(store, llm, tools),
    ))
}

/// Worker whose fake LLM fails its next `transient_failures` generate calls
/// with a transient retryable error (tiny suggested delay), then behaves
/// normally. Pass exactly the retry budget to exercise exhaustion followed by
/// recovery on the next run.
pub async fn fake_worker_activities_with_transient_llm_failures(
    transient_failures: usize,
) -> anyhow::Result<WorkerActivities> {
    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let llm = Arc::new(FakeLlm::new(blobs.clone()).with_transient_failures(transient_failures))
        as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
    Ok(WorkerActivities::for_universe(
        live_universe_id()?,
        ActivityState::from_pg_store(store, llm, tools),
    ))
}

/// Worker whose fake LLM answers its next `refused_generations` generate calls
/// with a result the harness refuses, then behaves normally.
pub async fn fake_worker_activities_with_refused_generations(
    refused_generations: usize,
) -> anyhow::Result<WorkerActivities> {
    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let llm = Arc::new(FakeLlm::new(blobs.clone()).with_refused_generations(refused_generations))
        as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
    Ok(WorkerActivities::for_universe(
        live_universe_id()?,
        ActivityState::from_pg_store(store, llm, tools),
    ))
}

/// Worker for active-run-control live tests: slow generations and/or
/// slow tool calls so cancel/steer/queue can land mid-run, with shared
/// counters to prove what the runtime actually executed or abandoned.
pub async fn fake_worker_activities_for_run_control(
    generation_delay: Duration,
    tool_call_delay: Duration,
    tool_rounds_before_final: usize,
) -> anyhow::Result<(WorkerActivities, FakeRuntimeCounters)> {
    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let counters = FakeRuntimeCounters::default();
    let llm = Arc::new(
        FakeLlm::new(blobs.clone())
            .with_tool_rounds(tool_rounds_before_final)
            .with_generation_delay(generation_delay)
            .with_counters(counters.clone()),
    ) as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(
        FakeTools::new(blobs)
            .with_call_delay(tool_call_delay)
            .with_counters(counters.clone()),
    ) as Arc<dyn CoreAgentTools>;
    Ok((
        WorkerActivities::for_universe(
            live_universe_id()?,
            ActivityState::from_pg_store(store, llm, tools),
        ),
        counters,
    ))
}

/// Worker whose fake LLM hangs every generate call while `stalled` is set,
/// so provider activities run into Temporal's timeouts instead of failing;
/// clear the switch to let later runs succeed.
pub async fn fake_worker_activities_with_stall_switch(
    stalled: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<(WorkerActivities, FakeRuntimeCounters)> {
    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let counters = FakeRuntimeCounters::default();
    let llm = Arc::new(
        FakeLlm::new(blobs.clone())
            .with_stall_switch(stalled)
            .with_counters(counters.clone()),
    ) as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
    Ok((
        WorkerActivities::for_universe(
            live_universe_id()?,
            ActivityState::from_pg_store(store, llm, tools),
        ),
        counters,
    ))
}

pub async fn fake_worker_activities_with_audio_transcriber(
    transcriber: Arc<dyn AudioTranscriber>,
) -> anyhow::Result<WorkerActivities> {
    fake_worker_activities_with_audio_processing(transcriber, None).await
}

pub async fn fake_worker_activities_with_audio_processing(
    transcriber: Arc<dyn AudioTranscriber>,
    transcoder: Option<Arc<dyn AudioTranscoder>>,
) -> anyhow::Result<WorkerActivities> {
    let mut state = fake_activity_state()
        .await?
        .with_audio_transcriber(transcriber);
    if let Some(transcoder) = transcoder {
        state = state.with_audio_transcoder(transcoder);
    }
    Ok(WorkerActivities::for_universe(live_universe_id()?, state))
}

pub async fn fake_activity_state() -> anyhow::Result<ActivityState> {
    let store = pg_store_from_env().await?;
    let blobs: Arc<dyn BlobStore> = store.clone();
    let llm = Arc::new(FakeLlm::new(blobs.clone())) as Arc<dyn CoreAgentLlm>;
    let tools = Arc::new(FakeTools::new(blobs)) as Arc<dyn CoreAgentTools>;
    Ok(ActivityState::from_pg_store(store, llm, tools))
}

pub fn final_assistant_text(run: &api::RunView) -> Option<&str> {
    run.entries.iter().rev().find_map(|entry| match entry.kind {
        ContextEntryKindView::Message {
            role: ContextMessageRoleView::Assistant,
        } => entry.text.as_deref(),
        _ => None,
    })
}

pub async fn wait_for_terminal_run(
    api: &temporal_runtime::gateway::GatewayAgentApi,
    session_id: &SessionId,
    run_id: &str,
) -> anyhow::Result<api::RunView> {
    wait_for_terminal_run_with_timeout(api, session_id, run_id, Duration::from_secs(30)).await
}

pub async fn wait_for_terminal_run_with_timeout(
    api: &temporal_runtime::gateway::GatewayAgentApi,
    session_id: &SessionId,
    run_id: &str,
    budget: Duration,
) -> anyhow::Result<api::RunView> {
    bounded_live_test(
        &format!("run {run_id} in session {session_id}"),
        budget,
        async {
            loop {
                let session = api
                    .read_session(SessionReadParams {
                        session_id: session_id.as_str().to_owned(),
                        run_limit: None,
                    })
                    .await?;
                if let Some(run) = session
                    .session
                    .runs
                    .into_iter()
                    .find(|run| run.id == run_id)
                    && matches!(
                        run.status,
                        RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
                    )
                {
                    return Ok(api
                        .read_run(api::RunReadParams {
                            session_id: session_id.as_str().to_owned(),
                            run_id: run.id,
                        })
                        .await?
                        .run);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        },
    )
    .await
}

/// A configuration with nothing but a model.
pub fn config_with_model(model: &ModelSelection) -> api::AgentConfig {
    api::AgentConfig {
        model: Some(api_projection::model_to_api(model).into()),
        ..Default::default()
    }
}

/// A change of a configuration that has a model, without any effect on the scripted ones.
pub fn limit_output(config: &mut api::AgentConfig, max_output_tokens: u32) {
    let model = config.model.as_mut().expect("a configuration with a model");
    model.options.max_output_tokens = Some(max_output_tokens);
}

/// Start a session with a configuration of its own, and everything else left out.
pub fn session_with(session_id: &SessionId, config: api::AgentConfig) -> api::SessionStartParams {
    api::SessionStartParams {
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        profile: None,
        config: Some(config),
        environment: None,
        delete_after_close_ms: None,
        integration: None,
    }
}

pub async fn start_text_run(
    api: &temporal_runtime::gateway::GatewayAgentApi,
    session_id: &SessionId,
    text: &str,
) -> anyhow::Result<api::RunSummaryView> {
    Ok(api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: text.to_owned(),
                }],
            },
            config: None,
        })
        .await?
        .run)
}

pub async fn read_run(
    api: &temporal_runtime::gateway::GatewayAgentApi,
    session_id: &SessionId,
    run_id: &str,
) -> anyhow::Result<Option<api::RunView>> {
    let response = api
        .read_run(api::RunReadParams {
            session_id: session_id.as_str().to_owned(),
            run_id: run_id.to_owned(),
        })
        .await?;
    Ok(Some(response.run))
}

pub async fn read_session_view(
    api: &temporal_runtime::gateway::GatewayAgentApi,
    session_id: &SessionId,
) -> anyhow::Result<api::SessionView> {
    Ok(api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?
        .session)
}

/// Drive the reconciler of `api`'s universe until the environment reaches
/// `expected`.
pub async fn wait_for_environment_state(
    api: &temporal_runtime::gateway::GatewayAgentApi,
    environment_id: &str,
    expected: api::EnvironmentStateView,
) -> anyhow::Result<api::EnvironmentView> {
    let started = Instant::now();
    loop {
        api.reconcile_environments_once().await?;
        let environment = api
            .read_environment(api::EnvironmentReadParams {
                environment_id: environment_id.to_owned(),
            })
            .await?
            .environment;
        if environment.state == expected {
            return Ok(environment);
        }
        if started.elapsed() > Duration::from_secs(20) {
            anyhow::bail!(
                "timed out waiting for environment {environment_id} to reach {expected:?}; current state is {:?} ({:?})",
                environment.state,
                environment.state_message
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub async fn wait_for_event(
    api: &temporal_runtime::gateway::GatewayAgentApi,
    id: &SessionId,
    matches: impl Fn(&api::SessionEventKindView) -> bool,
) -> anyhow::Result<()> {
    let mut after = None;
    loop {
        let page = api
            .read_session_events(api::SessionEventsReadParams {
                session_id: id.to_string(),
                direction: api::SessionEventDirection::Forward,
                before: None,
                after,
                limit: Some(64),
                wait_ms: Some(10_000),
            })
            .await?;
        if page.events.iter().any(|event| matches(&event.kind)) {
            return Ok(());
        }
        after = page.next_cursor.or(after);
    }
}

pub async fn wait_until(
    what: &str,
    timeout: Duration,
    mut check: impl AsyncFnMut() -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    let started = Instant::now();
    loop {
        if check().await? {
            return Ok(());
        }
        if started.elapsed() > timeout {
            anyhow::bail!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Remove a universe that a test created, with everything in it. Nothing may still
/// work on it.
pub async fn remove_universe_rows(
    store: &store_pg::PgStore,
    universe_id: uuid::Uuid,
) -> anyhow::Result<()> {
    let objects = store_pg::list_universe_object_keys(store.pool(), universe_id).await?;
    let mut tx = store.pool().begin().await?;
    for query in [
        "DELETE FROM environments WHERE universe_id=$1",
        "DELETE FROM session_checkpoints WHERE universe_id=$1",
        "DELETE FROM cas_blob_edges WHERE universe_id=$1",
        "DELETE FROM universes WHERE universe_id=$1",
    ] {
        sqlx::query(query)
            .bind(universe_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    let cleanup = store.delete_blob_objects(&objects).await;
    anyhow::ensure!(
        cleanup.failures.is_empty(),
        "object cleanup: {:?}",
        cleanup.failures
    );
    Ok(())
}

/// Run `body` against a fresh universe on the production wiring: its gateway
/// from a runtime with `gateway_catalog`, and a sessions worker whose
/// activities come from a runtime with `worker_catalog`. Passing two catalogs
/// stands for a deployment whose catalog changed between a session's start
/// and its next run. Workflows the body starts are terminated afterwards.
pub async fn run_with_catalog_runtimes<F, Fut>(
    gateway_catalog: Arc<llm_catalog::ModelCatalog>,
    worker_catalog: Arc<llm_catalog::ModelCatalog>,
    body: F,
) -> anyhow::Result<()>
where
    F: FnOnce(Arc<temporal_runtime::gateway::GatewayAgentApi>, Client, uuid::Uuid) -> Fut,
    Fut: Future<Output = anyhow::Result<Vec<SessionId>>>,
{
    let task_queue = format!("lightspeed-agent-live-{}", uuid::Uuid::new_v4().simple());
    let runtime = worker_runtime()?;
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let runtime_with = |catalog| async {
        anyhow::Ok(Arc::new(
            UniverseRuntime::new(
                client.clone(),
                task_queue.clone(),
                None,
                DeploymentStores::from_env().await?,
            )?
            .with_model_catalog(catalog),
        ))
    };
    let gateway = runtime_with(gateway_catalog).await?;
    let workers = runtime_with(worker_catalog).await?;
    let activities = WorkerActivities::with_runtime(workers);
    let mut worker =
        SessionsWorkers::new(&runtime, client.clone(), task_queue.clone(), activities)?;
    let shutdown_worker = worker.shutdown_handle();
    let worker_future = worker.run();
    tokio::pin!(worker_future);

    let universe_id = uuid::Uuid::new_v4();
    let client_future = with_request_context(
        RequestContext::local(api::AccessScope::Universe { universe_id }),
        Box::pin(async {
            store_pg::create_universe(gateway.stores().pool(), universe_id).await?;
            let api = gateway.state_for(universe_id).await?.api.clone();
            body(api, client.clone(), universe_id).await
        }),
    );
    tokio::pin!(client_future);

    let client_result = tokio::select! {
        worker_result = worker_future.as_mut() => {
            return match worker_result {
                Ok(()) => Err(anyhow::anyhow!("Temporal worker stopped before the live test completed")),
                Err(error) => Err(error.context("Temporal worker failed")),
            };
        }
        client_result = bounded_live_test("session client", LIVE_TEST_BUDGET, client_future.as_mut()) => client_result,
    };
    if let Ok(sessions) = &client_result {
        for session_id in sessions {
            let workflow_id = temporal_workflow::compose_workflow_id(universe_id, session_id);
            let _ = client
                .get_workflow_handle::<AgentSessionWorkflow>(workflow_id)
                .terminate(
                    WorkflowTerminateOptions::builder()
                        .reason("model catalog live test cleanup")
                        .build(),
                )
                .await;
        }
    }
    shutdown_worker();
    let shutdown_result = bounded_live_test(
        "Temporal worker shutdown",
        Duration::from_secs(10),
        worker_future.as_mut(),
    )
    .await;
    client_result.map(drop).and(shutdown_result)
}

/// A catalog of the built-in data plus one deployment file.
pub fn catalog_with(file: &str) -> Arc<llm_catalog::ModelCatalog> {
    Arc::new(
        llm_catalog::ModelCatalog::with_deployment_files(&[llm_catalog::CatalogSource {
            name: "live-test.yaml",
            text: file,
        }])
        .expect("live test catalog file"),
    )
}

pub async fn terminate_live_session(client: &Client, session_id: &SessionId, reason: &str) {
    if let Ok(handle) = live_workflow_handle(client, session_id) {
        let _ = handle
            .terminate(WorkflowTerminateOptions::builder().reason(reason).build())
            .await;
    }
}

/// Make Temporal forget the workflow of a session, as a move to another namespace does.
pub async fn forget_live_session(client: &Client, session_id: &SessionId) -> anyhow::Result<()> {
    use temporalio_client::{NamespacedClient as _, grpc::WorkflowService};
    use temporalio_common::protos::temporal::api::{
        common::v1::WorkflowExecution, workflowservice::v1::DeleteWorkflowExecutionRequest,
    };
    let request = DeleteWorkflowExecutionRequest {
        namespace: client.namespace(),
        workflow_execution: Some(WorkflowExecution {
            workflow_id: temporal_workflow::compose_workflow_id(live_universe_id()?, session_id),
            run_id: String::new(),
        }),
    };
    WorkflowService::delete_workflow_execution(
        &mut client.clone(),
        tonic::IntoRequest::into_request(request),
    )
    .await?;
    let handle = live_workflow_handle(client, session_id)?;
    wait_until(
        "Temporal to forget the workflow",
        // It deletes in the background, and takes its time while other tests run.
        Duration::from_secs(90),
        async || {
            Ok(matches!(
                handle
                    .describe(temporalio_client::WorkflowDescribeOptions::default())
                    .await,
                Err(temporalio_client::errors::WorkflowInteractionError::NotFound(_))
            ))
        },
    )
    .await
}

pub async fn wait_for_admission_failure(
    client: &Client,
    session_id: &SessionId,
    kind: AgentAdmissionFailureKind,
) -> anyhow::Result<()> {
    let handle = live_workflow_handle(client, session_id)?;
    let started = Instant::now();
    loop {
        if started.elapsed() > Duration::from_secs(30) {
            anyhow::bail!("timed out waiting for admission failure {kind:?}");
        }
        let status = handle
            .query(
                AgentSessionWorkflow::status,
                (),
                WorkflowQueryOptions::default(),
            )
            .await?;
        if status
            .admission_failures
            .iter()
            .any(|failure| failure.kind == kind)
        {
            assert_eq!(status.fatal_error, None);
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub async fn wait_for_session_lifecycle(
    api: &temporal_runtime::gateway::GatewayAgentApi,
    session_id: &SessionId,
    expected: SessionLifecycleStatus,
) -> anyhow::Result<()> {
    let started = Instant::now();
    loop {
        if started.elapsed() > Duration::from_secs(30) {
            anyhow::bail!("timed out waiting for session lifecycle {expected:?}");
        }
        let session = api
            .read_session(SessionReadParams {
                session_id: session_id.as_str().to_owned(),
                run_limit: None,
            })
            .await?;
        if session.session.lifecycle_status == expected {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub fn require_storage_live_env() -> anyhow::Result<()> {
    if env::var("LIGHTSPEED_POSTGRES_URL")
        .or_else(|_| env::var("LIGHTSPEED_TEST_POSTGRES_URL"))
        .is_err()
    {
        anyhow::bail!(
            "temporal live test requires LIGHTSPEED_POSTGRES_URL or LIGHTSPEED_TEST_POSTGRES_URL"
        );
    }
    if env::var("LIGHTSPEED_PG_UNIVERSE_ID").is_err() {
        anyhow::bail!("temporal live test requires LIGHTSPEED_PG_UNIVERSE_ID");
    }
    Ok(())
}

pub fn require_openai_live_env() -> anyhow::Result<()> {
    let api_key = env::var("OPENAI_API_KEY").map_err(|_| {
        anyhow::anyhow!("OPENAI_API_KEY must be set to run the OpenAI Agent live test")
    })?;
    if api_key.trim().is_empty() {
        anyhow::bail!("OPENAI_API_KEY is set but empty");
    }
    Ok(())
}

/// The environment variable that holds a built-in provider's live-test key.
pub fn provider_key_env(provider_id: &str) -> anyhow::Result<&'static str> {
    match provider_id {
        "openai" => Ok("OPENAI_API_KEY"),
        "anthropic" => Ok("ANTHROPIC_API_KEY"),
        "deepseek" => Ok("DEEPSEEK_API_KEY"),
        other => anyhow::bail!("no environment variable holds a key for model provider {other}"),
    }
}

/// A built-in provider's live-test key from its environment variable.
pub fn provider_key_from_env(provider_id: &str) -> anyhow::Result<String> {
    let name = provider_key_env(provider_id)?;
    let key = env::var(name).map_err(|_| {
        anyhow::anyhow!("{name} must be set to declare model provider {provider_id} for this test")
    })?;
    let key = key.trim();
    if key.is_empty() {
        anyhow::bail!("{name} is set but empty; it is the key of model provider {provider_id}");
    }
    Ok(key.to_owned())
}

/// The declaration that puts a built-in provider with its key from the
/// environment into `vault`.
pub fn provider_put_from_env(
    vault: &str,
    provider_id: &str,
) -> anyhow::Result<api::CredentialProviderPutParams> {
    let endpoint = (provider_id == "deepseek").then(|| api::ModelEndpointConfig {
        base_url: env::var("DEEPSEEK_BASE_URL")
            .unwrap_or_else(|_| "https://api.deepseek.com".to_owned()),
        headers: Default::default(),
        api_kinds: vec!["openai:completions".to_owned()],
    });
    Ok(api::CredentialProviderPutParams {
        vault: vault.to_owned(),
        provider_id: provider_id.to_owned(),
        display_name: None,
        config: api::CredentialProviderConfigInput::ModelApiKey { endpoint },
        secret: Some(provider_key_from_env(provider_id)?),
        clear_secret: false,
        dry_run: false,
        bindable: None,
    })
}

/// Handle of the shared vault the live suites keep their model keys in.
pub const LIVE_TESTS_VAULT: &str = "live-tests";

/// Give a universe a built-in model provider (`openai`, `anthropic`, `deepseek`)
/// through the test-owned shared vault [`LIVE_TESTS_VAULT`], with its key from the
/// environment. The runtime reads no provider key
/// from its environment, so a suite that calls a real model provides the
/// provider it uses.
///
/// The universe's own vault is never written: a record there would outrank
/// every attached vault, including the one `./dev.sh` seeds, and stay after
/// the test. The vault is created when missing and its provider refreshed on
/// every call; the vault is appended to the universe's list when missing,
/// leaving every other attached vault where it is.
pub async fn provide_model_through_live_tests_vault(
    client: &Client,
    universe_id: uuid::Uuid,
    provider_id: &str,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use api::{DeploymentApiService as _, VaultApiService as _};

    let provider = provider_put_from_env(LIVE_TESTS_VAULT, provider_id)?;
    let deployment = live_deployment_api(client).await?;
    let stores = DeploymentStores::from_env().await?;
    with_request_context(RequestContext::local(api::AccessScope::Deployment), async {
        deployment
            .create_vault(api::DeploymentVaultCreateParams {
                vault_id: None,
                handle: LIVE_TESTS_VAULT.to_owned(),
                display_name: Some("Live tests".to_owned()),
                metadata: Default::default(),
            })
            .await
            .context("create the live tests vault")?;
        deployment
            .shared_vault_api(LIVE_TESTS_VAULT)
            .await
            .context("open the live tests vault")?
            .put_credential_provider(provider)
            .await
            .with_context(|| format!("put model provider {provider_id} in the live tests vault"))?;
        let universe = universe_id.to_string();
        let current = store_pg::read_universe_vaults(stores.pool(), universe_id)
            .await
            .context("read the universe's vaults")?;
        if current
            .iter()
            .any(|vault| vault.handle.as_deref() == Some(LIVE_TESTS_VAULT))
        {
            return Ok(());
        }
        let mut shared: Vec<String> = current
            .into_iter()
            .filter(|vault| !vault.own)
            .map(|vault| vault.vault_id.to_string())
            .collect();
        shared.push(LIVE_TESTS_VAULT.to_owned());
        deployment
            .put_universe_vaults(api::DeploymentUniverseVaultsPutParams {
                universe,
                vaults: shared,
            })
            .await
            .context("attach the live tests vault")?;
        anyhow::Ok(())
    })
    .await
}

/// A deployment API over the local stores, for test setup and cleanup.
pub async fn live_deployment_api(client: &Client) -> anyhow::Result<GatewayDeploymentApi> {
    let runtime = UniverseRuntime::new(
        client.clone(),
        format!("lightspeed-live-setup-{}", uuid::Uuid::new_v4().simple()),
        None,
        DeploymentStores::from_env().await?,
    )?;
    Ok(GatewayDeploymentApi::new(Arc::new(runtime)))
}

/// Undo what a shared-vault live test made: detach every shared vault of its
/// universe, delete its vault, then delete the universe. Every step runs even
/// when an earlier one failed, and a step whose target was never made counts
/// as done, so it is safe after a setup that failed part way. The test's MCP
/// servers and environment bindings that name the vault must be gone first.
/// Returns the first failure.
pub async fn remove_test_vault_and_universe(
    deployment: &GatewayDeploymentApi,
    universe_id: uuid::Uuid,
    vault: &str,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use api::DeploymentApiService as _;

    fn done_or_absent<T>(result: Result<T, api::AgentApiError>) -> anyhow::Result<()> {
        match result {
            Ok(_) => Ok(()),
            Err(error) if error.kind == api::AgentApiErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    with_request_context(RequestContext::local(api::AccessScope::Deployment), async {
        let detached = done_or_absent(
            deployment
                .put_universe_vaults(api::DeploymentUniverseVaultsPutParams {
                    universe: universe_id.to_string(),
                    vaults: Vec::new(),
                })
                .await,
        )
        .with_context(|| format!("detach the vaults of test universe {universe_id}"));
        let vault_deleted = done_or_absent(
            deployment
                .delete_vault(api::DeploymentVaultDeleteParams {
                    vault: vault.to_owned(),
                })
                .await,
        )
        .with_context(|| format!("delete test vault {vault}"));
        let universe_deleted = done_or_absent(
            deployment
                .delete_universe(api::DeploymentUniverseDeleteParams {
                    universe: universe_id.to_string(),
                })
                .await,
        )
        .with_context(|| format!("delete test universe {universe_id}"));
        detached.and(vault_deleted).and(universe_deleted)
    })
    .await
}

pub fn openai_live_model() -> ModelSelection {
    ModelSelection {
        api_kind: ProviderApiKind::OpenAiResponses,
        provider_id: "openai".to_owned(),
        model: env::var("LIGHTSPEED_OPENAI_MODEL")
            .or_else(|_| env::var("OPENAI_RESPONSES_MODEL"))
            .or_else(|_| env::var("OPENAI_LIVE_MODEL"))
            .unwrap_or_else(|_| "gpt-6.2-sol".to_owned()),
    }
}

/// OpenAI refuses tools over Chat Completions for its current models, so sessions on
/// this API run on DeepSeek.
pub fn chat_completions_live_model() -> ModelSelection {
    ModelSelection {
        api_kind: ProviderApiKind::OpenAiCompletions,
        provider_id: "deepseek".to_owned(),
        model: env::var("DEEPSEEK_COMPLETIONS_MODEL")
            .unwrap_or_else(|_| "deepseek-flash".to_owned()),
    }
}

/// Tests that exercise omitted models configure the same durable policy as clients.
pub async fn seed_agent_default(
    store: &store_pg::PgStore,
    model: &ModelSelection,
) -> anyhow::Result<()> {
    store.ensure_universe().await?;
    let current = store.read_model_defaults().await?;
    store
        .put_model_defaults(api::ModelDefaultsPutParams {
            slot: api::ModelDefaultSlot::AgentRun,
            model: Some(api::ModelConfig {
                provider_id: model.provider_id.clone(),
                api_kind: match model.api_kind {
                    ProviderApiKind::OpenAiResponses => "openai:responses",
                    ProviderApiKind::OpenAiCompletions => "openai:completions",
                    ProviderApiKind::AnthropicMessages => "anthropic:messages",
                }
                .into(),
                model: model.model.clone(),
            }),
            expected_revision: Some(current.revision),
        })
        .await?;
    Ok(())
}

/// The content that an agent's reference means.
pub async fn referenced(
    blobs: &dyn BlobStore,
    reference: &serde_json::Value,
) -> anyhow::Result<harness::BlobRef> {
    let reference = reference
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no reference: {reference}"))?;
    anyhow::ensure!(reference.starts_with("ref:"), "{reference}");
    Ok(tools::content::find_content(blobs, reference).await?.0)
}

/// What an agent sees of a content with this name.
pub fn named(bytes: &[u8], name: &str) -> String {
    harness::content_refs::written_ref(&harness::BlobRef::from_bytes(bytes), Some(name), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn live_test_deadline_covers_a_stuck_request() {
        let error = bounded_live_test(
            "stuck request",
            Duration::from_millis(10),
            std::future::pending::<anyhow::Result<()>>(),
        )
        .await
        .expect_err("a pending API request must not bypass the deadline");
        assert!(error.to_string().contains("stuck request"));
    }
}
