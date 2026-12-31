//! A scripted model, and machines and workers that can be killed like processes.
#![allow(dead_code)]

use std::{
    collections::VecDeque,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use api::AgentApiService;
use async_trait::async_trait;
use environment_daemon::DaemonRuntime;
use harness::{
    ContextEntryInput, ContextEntryKind, ContextMessageRole, CoreAgentIoError, CoreAgentLlm,
    LlmFinish, LlmGenerationFacts, LlmGenerationRequest, LlmGenerationResult, LlmGenerationStatus,
    ObservedToolCall, ToolCallId, ToolName, storage::BlobStore,
};
use serde_json::Value;
use temporal_runtime::{
    DeploymentStores, UniverseRuntime,
    agents::AgentApiSubagentRuntime,
    environments::gateway::EnvironmentGatewayClientConfig,
    gateway::GatewayAgentApi,
    worker::{
        ActivityState, CodeWorkerActivities, SessionTools, WorkerActivities, code_worker,
        worker_runtime,
    },
};
use temporal_workflow::{TemporalConnectionConfig, connect_temporal};
use uuid::Uuid;

use crate::support::live::{SessionsWorkers, wait_until};

/// How long a machine or a process may take to come or go.
pub const SETTLE: Duration = Duration::from_secs(30);

/// What the model does next.
pub enum Say {
    Calls(Vec<(&'static str, Value)>),
    Answer(&'static str),
}

pub fn call(tool: &'static str, arguments: Value) -> Say {
    Say::Calls(vec![(tool, arguments)])
}

/// The reference that `file_reference` shows to a model.
pub fn shown_reference(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    line.strip_prefix("Reference: ")
        .unwrap_or_else(|| panic!("no reference: {text}"))
        .to_owned()
}

/// The context of one model call: what kind of entry it is, and its text.
#[derive(Clone, Debug)]
pub struct Shown(pub Vec<(&'static str, String)>);

impl Shown {
    pub fn last(&self, kind: &str) -> &str {
        self.0
            .iter()
            .rev()
            .find(|(entry, _)| *entry == kind)
            .map(|(_, text)| text.as_str())
            .unwrap_or_else(|| panic!("no {kind} in {self:#?}"))
    }

    pub fn last_result(&self) -> &str {
        self.last("result")
    }

    pub fn last_user(&self) -> &str {
        self.last("user")
    }

    /// The promises of the commands that the latest `count` calls left running.
    pub fn promises(&self, count: usize) -> Vec<String> {
        let results = self
            .0
            .iter()
            .filter(|(kind, _)| *kind == "result")
            .collect::<Vec<_>>();
        results[results.len() - count..]
            .iter()
            .map(|(_, text)| {
                let (_, rest) = text
                    .split_once("Process running as ")
                    .unwrap_or_else(|| panic!("no running command in {text}"));
                rest.lines().next().unwrap_or_default().to_owned()
            })
            .collect()
    }

    pub fn promise(&self) -> String {
        self.promises(1).remove(0)
    }

    pub fn mentions(&self, part: &str) -> usize {
        self.0
            .iter()
            .map(|(_, text)| text.matches(part).count())
            .sum()
    }
}

pub type Step = Box<dyn FnOnce(&Shown) -> Say + Send>;

/// One step for every model call that is expected, in order.
#[derive(Default)]
pub struct Script {
    pub steps: Mutex<VecDeque<Step>>,
    pub shown: Mutex<Vec<Shown>>,
    /// Why the script and the session went apart.
    pub broken: Mutex<Option<String>>,
}

impl Script {
    pub fn then(&self, step: impl FnOnce(&Shown) -> Say + Send + 'static) -> &Self {
        self.steps.lock().unwrap().push_back(Box::new(step));
        self
    }

    pub fn model_calls(&self) -> usize {
        self.shown.lock().unwrap().len()
    }

    pub fn finish(&self) -> anyhow::Result<()> {
        if let Some(broken) = self.broken.lock().unwrap().take() {
            anyhow::bail!("{broken}");
        }
        let left = self.steps.lock().unwrap().len();
        anyhow::ensure!(left == 0, "{left} steps of the script never happened");
        Ok(())
    }
}

pub struct ScriptedLlm {
    pub blobs: Arc<dyn BlobStore>,
    pub script: Arc<Script>,
}

pub fn io_error(error: impl std::fmt::Display) -> CoreAgentIoError {
    CoreAgentIoError::Failed {
        message: error.to_string(),
    }
}

#[async_trait]
impl CoreAgentLlm for ScriptedLlm {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let mut shown = Vec::new();
        for entry in &request.request.context.entries {
            let kind = match &entry.kind {
                ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                } => "user",
                ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant,
                } => "assistant",
                ContextEntryKind::ToolCall { .. } => "call",
                ContextEntryKind::ToolResult { .. } => "result",
                _ => "other",
            };
            let text = self
                .blobs
                .read_bytes(&entry.content.content_ref)
                .await
                .map_err(io_error)?;
            shown.push((kind, String::from_utf8_lossy(&text).into_owned()));
        }
        let shown = Shown(shown);
        self.script.shown.lock().unwrap().push(shown.clone());
        let step = self.script.steps.lock().unwrap().pop_front();
        let say = match step {
            Some(step) => step(&shown),
            None => {
                *self.script.broken.lock().unwrap() =
                    Some(format!("nobody expected another model call: {shown:#?}"));
                Say::Answer("unexpected")
            }
        };

        let entry = |kind, reference| ContextEntryInput {
            kind,
            content: harness::ContentRef::text(reference),
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        };
        let put = |text: String| self.blobs.put_bytes(text.into_bytes());
        let mut entries = Vec::new();
        let mut tool_calls = Vec::new();
        let finish = match say {
            Say::Answer(text) => {
                entries.push(entry(
                    ContextEntryKind::Message {
                        role: ContextMessageRole::Assistant,
                    },
                    put(text.to_owned()).await.map_err(io_error)?,
                ));
                LlmFinish::Stop
            }
            Say::Calls(calls) => {
                for (index, (tool, arguments)) in calls.into_iter().enumerate() {
                    let tool_id = test_support::scripted_tool_id(&request, tool)
                        .ok_or_else(|| io_error(format!("the session does not offer {tool}")))?;
                    let arguments_ref = put(arguments.to_string()).await.map_err(io_error)?;
                    let call_id =
                        ToolCallId::new(format!("call_{}_{index}", request.turn_id.as_u64()));
                    let name = ToolName::new(tool);
                    entries.push(entry(
                        ContextEntryKind::ToolCall {
                            call_id: call_id.clone(),
                            name: name.clone(),
                        },
                        arguments_ref.clone(),
                    ));
                    tool_calls.push(ObservedToolCall {
                        call_id,
                        target: Some(tool_id.into()),
                        tool_name: name,
                        provider_kind: None,
                        arguments_ref,
                        native_call_ref: None,
                    });
                }
                LlmFinish::ToolCalls
            }
        };
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: entries,
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: None,
                finish,
                usage: None,
                tool_calls,
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        })
    }
}

/// Everything the workers of one test need to know to start.
#[derive(Clone)]
pub struct WorkersSetup {
    pub universe: Uuid,
    pub queue: String,
    pub code_queue: String,
    pub gateway: EnvironmentGatewayClientConfig,
    pub script: Arc<Script>,
    /// Asks these workers to stop as a runtime that gets a signal does.
    pub stop: Arc<tokio::sync::Notify>,
}

/// Work that can be killed like a process: it has a thread and a runtime of its own,
/// and nothing in it gets to finish or to say goodbye.
pub struct Killable {
    pub stop: Option<tokio::sync::oneshot::Sender<()>>,
    pub thread: Option<std::thread::JoinHandle<()>>,
}

impl Killable {
    pub fn spawn<F>(name: &str, work: impl FnOnce() -> F + Send + 'static) -> anyhow::Result<Self>
    where
        F: Future<Output = anyhow::Result<()>>,
    {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let label = name.to_owned();
        let thread = std::thread::Builder::new()
            .name(label.clone())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("a tokio runtime");
                runtime.block_on(async {
                    tokio::select! {
                        result = Box::pin(work()) => {
                            if let Err(error) = result {
                                eprintln!("{label} ended: {error:#}");
                            }
                        }
                        _ = stopped => {}
                    }
                });
                runtime.shutdown_background();
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    pub fn has_ended(&self) -> bool {
        self.thread
            .as_ref()
            .is_none_or(|thread| thread.is_finished())
    }

    pub fn kill(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Killable {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The workers of a runtime process.
pub async fn start_workers(setup: WorkersSetup) -> anyhow::Result<Killable> {
    let (ready, is_ready) = tokio::sync::oneshot::channel();
    let workers = Killable::spawn("the workers", move || serve(setup, ready))?;
    is_ready
        .await
        .map_err(|_| anyhow::anyhow!("the workers did not start"))?;
    Ok(workers)
}

pub async fn serve(
    setup: WorkersSetup,
    ready: tokio::sync::oneshot::Sender<()>,
) -> anyhow::Result<()> {
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let universes = UniverseRuntime::new(
        client.clone(),
        setup.queue.clone(),
        None,
        DeploymentStores::from_env().await?,
    )?;
    let store = universes.state_for(setup.universe).await?.store.clone();
    let api = Arc::new(
        GatewayAgentApi::builder(client.clone(), store.clone())
            .with_task_queue(setup.queue.clone())
            .with_code_task_queue(setup.code_queue.clone())
            .with_environment_gateway(setup.gateway.clone())
            .build(),
    );
    let tools = Arc::new(
        SessionTools::from_pg_store(store.clone()).with_environment_gateway(setup.gateway.clone()),
    );
    let llm = Arc::new(ScriptedLlm {
        blobs: store.clone(),
        script: setup.script,
    });
    let state = ActivityState::from_pg_store(store, llm, tools.clone())
        .with_hosted_tools(tools)
        .with_model_calls(api.model_calls())
        .with_subagent_runtime(Arc::new(AgentApiSubagentRuntime::new(api.clone())))
        .with_workflow_tool_executions(client.clone())
        .with_code_task_queue(setup.code_queue.clone())
        .with_environment_gateway(setup.gateway);
    let runtime = worker_runtime()?;
    let mut sessions = SessionsWorkers::new(
        &runtime,
        client.clone(),
        setup.queue,
        WorkerActivities::for_universe(setup.universe, state),
    )?;
    let mut code = code_worker(
        &runtime,
        client,
        setup.code_queue,
        CodeWorkerActivities::for_universe(setup.universe, api, 2)?,
    )?;
    let _ = ready.send(());
    let shutdowns = (sessions.shutdown_handle(), code.shutdown_handle());
    let stopping = async {
        setup.stop.notified().await;
        (shutdowns.0)();
        (shutdowns.1)();
        Ok(())
    };
    tokio::try_join!(
        sessions.run(),
        async { code.run().await.map_err(anyhow::Error::from) },
        stopping,
    )?;
    Ok(())
}

/// A daemon that registers itself. Its environment outlives it.
pub struct Machine {
    pub root: PathBuf,
    pub state_dir: PathBuf,
    pub connect_url: String,
    pub registration_key: String,
    pub environment_id: String,
    pub running: Mutex<Option<Killable>>,
}

impl Machine {
    pub fn start(&self) -> anyhow::Result<()> {
        use environment_daemon::{
            config::{DaemonConfig, RegistrationConfig},
            upgrade::resolve_discovery_url,
        };
        let mut registration = RegistrationConfig::new(
            self.connect_url.clone(),
            resolve_discovery_url(Some(&self.connect_url), None)?,
        );
        registration.registration_key = Some(environment_protocol::bytes::SecretString::new(
            self.registration_key.clone(),
        ));
        let config = DaemonConfig {
            listen: None,
            cwd: self.root.clone(),
            fs_root: self.root.clone(),
            state_dir: self.state_dir.clone(),
            read_only_fs: false,
            registration: Some(registration),
            scrubbed_env: Vec::new(),
        };
        let daemon = Killable::spawn("the daemon", move || async move {
            // The one before may still be letting go of the state directory.
            let started = std::time::Instant::now();
            let daemon = loop {
                match DaemonRuntime::new(config.clone()) {
                    Ok(daemon) => break daemon,
                    Err(_) if started.elapsed() < SETTLE => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(error) => return Err(error),
                }
            };
            anyhow::bail!("{:?}", environment_daemon::server::run(daemon).await)
        })?;
        *self.running.lock().unwrap() = Some(daemon);
        Ok(())
    }

    pub fn crash(&self) {
        drop(self.running.lock().unwrap().take());
    }

    /// Wait for the process that wrote its id to `name` in the machine's folder.
    pub async fn process(&self, name: &str) -> anyhow::Result<i32> {
        let path = self.root.join(name);
        let mut pid = None;
        wait_until(name, SETTLE, async || {
            pid = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| text.trim().parse().ok());
            Ok(pid.is_some())
        })
        .await?;
        Ok(pid.expect("found above"))
    }
}

pub async fn registered_machine(
    api: &GatewayAgentApi,
    directory: &Path,
    connect_url: String,
) -> anyhow::Result<Machine> {
    let key = api
        .create_environment_registration_key(api::EnvironmentRegistrationKeyCreateParams {
            registration_key_id: None,
            display_name: "commands live test".to_owned(),
            identity_mode: api::EnvironmentIdentityModeView::Persistent,
            max_active_environments: Some(1),
            ephemeral_disconnect_grace_ms: None,
            offline_close_after_ms: None,
            declared_only: false,
            expires_at_ms: None,
        })
        .await?;
    let key_id = key.registration_key.registration_key_id.clone();
    let root = directory.join("root");
    std::fs::create_dir_all(&root)?;
    let mut machine = Machine {
        root: root.canonicalize()?,
        state_dir: directory.join("state"),
        connect_url,
        registration_key: key.secret.0,
        environment_id: String::new(),
        running: Mutex::new(None),
    };
    machine.start()?;
    wait_until("the daemon to register", SETTLE, async || {
        let environments = api
            .list_environments(api::EnvironmentListParams {
                registration_key_id: Some(key_id.clone()),
                ..Default::default()
            })
            .await?
            .environments;
        let Some(environment) = environments
            .into_iter()
            .find(|environment| environment.state == api::EnvironmentStateView::Open)
        else {
            return Ok(false);
        };
        machine.environment_id = environment.environment_id;
        Ok(true)
    })
    .await?;
    Ok(machine)
}
