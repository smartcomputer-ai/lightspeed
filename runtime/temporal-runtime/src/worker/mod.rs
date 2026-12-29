//! Temporal worker process support and activity implementations.

mod activities;
pub(crate) use activities::run_model_facts;
mod agent_directory;
mod bots;
mod code;
mod fake;
pub(crate) mod mcp;
pub(crate) mod mcp_environment;
mod reaper;
mod secrets;
mod session_content;
mod session_tools;
mod universes;

use temporalio_client::Client;
use temporalio_sdk::{
    Runtime, Worker, WorkerOptions,
    runtime::{
        RuntimeOptions,
        worker_tuner::{FixedSizeSlotSupplier, TunerHolder},
    },
};

use temporal_workflow::{BotControllerWorkflow, BotTriggerFireWorkflow};

pub use activities::{
    ActivityState, AudioActivityDeps, AudioTranscodeError, AudioTranscodeOutput,
    AudioTranscodeRequest, AudioTranscoder, AudioTranscriber, AudioTranscription,
    AudioTranscriptionError, AudioTranscriptionRequest, FfmpegAudioTranscoder, LlmActivityDeps,
    RuntimeProjectionActivityDeps, StorageActivityDeps, ToolActivityDeps, WorkerActivities,
    default_audio_transcoder_from_env, subagent_catalog_snapshot,
};
pub(crate) use activities::{default_vaults, seal_open_items};
pub use bots::BotWorkerActivities;
pub use code::CodeWorkerActivities;
pub use fake::{FAKE_TRANSIENT_RETRY_AFTER, FakeLlm, FakeRuntimeCounters, FakeTools};
pub use reaper::{
    CasBlobSweeper, CasSweepStats, PromiseReaper, ReaperStats, SessionRetentionReaper,
    SessionRetentionReaperStats,
};
pub use secrets::{BrokerSecretResolver, StoredModelProviderResolver, StoredProviderKeyResolver};
pub use session_tools::{CodeToolCallExecution, SessionTools, ToolCallExecution};
pub use temporal_workflow::{
    ACTIVITY_APPEND_EVENTS, ACTIVITY_CANCEL_WORKFLOW_TOOL_EXECUTION,
    ACTIVITY_CHECK_WORKFLOW_TOOL_EXECUTION, ACTIVITY_CONTEXT_COMPACT,
    ACTIVITY_CREATE_OR_LOAD_SESSION, ACTIVITY_LLM_GENERATE, ACTIVITY_MATERIALIZE_AWAIT_RESULT,
    ACTIVITY_PREPARE_JOINED_CONTEXT, ACTIVITY_PUT_BLOB, ACTIVITY_READ_BLOB,
    ACTIVITY_START_WORKFLOW_TOOL_EXECUTION, ACTIVITY_STOP_COMMAND,
    ACTIVITY_SUBAGENT_FINISH_ASSIGNMENT, ACTIVITY_SUBAGENT_LIVENESS, ACTIVITY_SUBAGENT_PREPARE,
    ACTIVITY_SUBAGENT_RESOLVE, ACTIVITY_TOOL_INVOKE_BATCH, ACTIVITY_TOOL_INVOKE_CALL,
    ACTIVITY_TOOL_PREPARE_PROMISE_CONTROLS, ACTIVITY_VALIDATE_WORKFLOW_TOOL_REPLY,
    ACTIVITY_WATCH_COMMANDS, AgentSessionWorkflow, AppendEventsRequest,
    ContextCompactActivityRequest, CreateOrLoadSessionRequest, CreateOrLoadSessionResult,
    DEFAULT_TASK_QUEUE, DEFAULT_TEMPORAL_NAMESPACE, DEFAULT_TEMPORAL_TARGET, FAKE_TOOL_NAME,
    LlmGenerateActivityRequest, PutBlobRequest, ReadBlobRequest, ReadBlobResult,
    SubagentExecutionWorkflow, ToolInvokeBatchActivityRequest, ToolInvokeCallActivityRequest,
    ToolPreparePromiseControlsActivityRequest, connect_temporal, default_run_config,
};
pub use temporal_workflow::{
    ACTIVITY_AWAIT_ENVIRONMENT_READY, AwaitEnvironmentReadyActivityRequest,
    AwaitEnvironmentReadyActivityResult, ToolInvokeCallActivityResult,
};

pub fn worker_runtime() -> anyhow::Result<Runtime> {
    Ok(Runtime::from_current_tokio(RuntimeOptions::default())?)
}

/// The `sessions` worker runs session and sub-agent workflows together with their
/// activities.
pub fn sessions_worker(
    runtime: &Runtime,
    client: Client,
    task_queue: String,
    activities: WorkerActivities,
) -> anyhow::Result<Worker> {
    let worker_options = WorkerOptions::new(task_queue)
        .register_workflow::<AgentSessionWorkflow>()?
        .register_workflow::<temporal_workflow::ExternalSessionWorkflow>()?
        .register_workflow::<temporal_workflow::TranscriptionWorkflow>()?
        .register_workflow::<SubagentExecutionWorkflow>()?
        .register_activities(activities)
        .build();
    Ok(Worker::new(runtime, client, worker_options)?)
}

/// Requests that only wait for commands. They cost next to nothing while they wait.
const COMMAND_WATCH_SLOTS: usize = 5_000;

/// How long a worker that stops leaves these requests alone. A wait can go on for as
/// long as its command, so another worker takes it over right away.
const COMMAND_WATCH_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The part of the `sessions` role that waits for running commands and stops them. A
/// wait holds its slot for as long as a command runs, so these have a queue and slots
/// of their own.
pub fn command_watch_worker(
    runtime: &Runtime,
    client: Client,
    sessions_queue: &str,
    activities: WorkerActivities,
) -> anyhow::Result<Worker> {
    // This worker has no workflows, so its other slots stay unused.
    let unused = FixedSizeSlotSupplier::new(1);
    let slots = TunerHolder::builder()
        .activity_task_slot_supplier(FixedSizeSlotSupplier::new(COMMAND_WATCH_SLOTS))
        .workflow_task_slot_supplier(unused)
        .local_activity_task_slot_supplier(unused)
        .nexus_task_slot_supplier(unused)
        .build();
    let worker_options =
        WorkerOptions::new(temporal_workflow::command_watch_task_queue(sessions_queue))
            .register_activities(activities)
            .tuner(slots)
            .graceful_shutdown_period(COMMAND_WATCH_GRACE)
            .build();
    Ok(Worker::new(runtime, client, worker_options)?)
}

/// The `bots` worker: bot controllers and trigger fires with their
/// activities.
pub fn bots_worker(
    runtime: &Runtime,
    client: Client,
    task_queue: String,
    activities: BotWorkerActivities,
) -> anyhow::Result<Worker> {
    let worker_options = WorkerOptions::new(task_queue)
        .register_workflow::<BotControllerWorkflow>()?
        .register_workflow::<BotTriggerFireWorkflow>()?
        .register_activities(activities)
        .build();
    Ok(Worker::new(runtime, client, worker_options)?)
}

/// The `code` role owns execution orchestration and interpreter activities.
pub fn code_worker(
    runtime: &Runtime,
    client: Client,
    task_queue: String,
    activities: CodeWorkerActivities,
) -> anyhow::Result<Worker> {
    let worker_options = WorkerOptions::new(task_queue)
        .register_workflow::<temporal_workflow::CodeExecutionWorkflow>()?
        .register_activities(activities)
        .build();
    Ok(Worker::new(runtime, client, worker_options)?)
}
