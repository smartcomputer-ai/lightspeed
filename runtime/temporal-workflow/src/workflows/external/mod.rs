//! Session controller for a locally configured harness. It owns the public
//! run queue, the ACP generation, and the committed environment journal cursor.
//!
//! Durable controller state is the fold of the session log
//! ([`ExternalSessionState`]): every event this controller appends is applied
//! to it, and a controller started for a session with history folds the stored
//! log. Continue-as-new carries the fold with the protocol correlation and the
//! receipts that the log does not record.
//!
//! The controller never appends while a journal pump is committing. A pump is
//! the only other writer of the log; a preempted pump is cancelled and awaited
//! until it returns what it committed.
mod admissions;
mod config;
mod instance;
mod steering;
mod workspace_syncs;

use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, UNIX_EPOCH},
};

use super::WorkflowContextExt;
use crate::{
    AgentActiveRunSummary, AgentAdmission, AgentAdmissionFailure, AgentFinishedRunSummary,
    AgentQueuedRunSummary, AgentSessionStatus, AppendEventsRequest, ExternalOpenRequest,
    ExternalSessionArgs, WorkflowActivities,
};
use acp::{AcpDriver, AcpPermission, AcpRequestId};
use futures::{FutureExt, pin_mut, select_biased};
use harness::{
    RunStatus,
    external::{ExternalEvent, ExternalRunFailure, ExternalSessionState},
};
use serde::{Deserialize, Serialize};
use temporalio_macros::{workflow, workflow_methods};
use temporalio_sdk::{
    CancellableFuture, ContinueAsNewOptions, SyncWorkflowContext, WorkflowContext,
    WorkflowContextView, WorkflowResult,
};

type Context = WorkflowContext<ExternalSessionWorkflow>;

/// Controller timing, in one place.
mod timing {
    use std::time::Duration;

    /// A cancelled prompt that has not ended by then is stopped with its process.
    pub(super) const CANCEL_ESCALATION: Duration = Duration::from_secs(10);
    /// Longest one journal pump waits while a run or a preparation is in flight.
    pub(super) const POLL_WAIT: Duration = Duration::from_secs(20);
    /// Longest one drain pump waits for a stopping process to settle.
    pub(super) const DRAIN_WAIT: Duration = Duration::from_secs(5);
    /// Longest a stopping process may take to settle before it is abandoned.
    pub(super) const DRAIN_BUDGET: Duration = Duration::from_secs(60);
    /// How long an ended prompt waits for the agent to acknowledge its steering.
    pub(super) const STEER_ACK_GRACE: Duration = Duration::from_secs(10);
    /// How long a configuration preparation may take.
    pub(super) const CONFIG_PREPARATION: Duration = Duration::from_secs(60);
    /// How long past a deadline a pump may run before the controller
    /// preempts it, as when the environment does not answer.
    pub(super) const DEADLINE_GRACE: Duration = Duration::from_secs(5);
    /// An idle process whose agent can load its conversation again retires
    /// after this; the next run loads the conversation in a fresh process.
    pub(super) const RESTORABLE_IDLE_RETIREMENT: Duration = Duration::from_secs(60);
    /// An idle process whose agent cannot load its conversation is stopped
    /// after this, which loses the conversation. It must stay below envd's read
    /// lease, which would stop the process anyway.
    pub(super) const NON_RESTORABLE_IDLE_STOP: Duration = Duration::from_secs(15 * 60);
}

/// Finished runs and refused admissions kept for status readers.
const MAX_RETAINED_SUMMARIES: usize = 256;

fn millis(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

/// What the log does not record about the active run.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RunProgress {
    /// A prompt for the run may have reached the agent.
    prompted: bool,
    /// When cancellation was requested.
    cancel_at: Option<u64>,
}

// Display text and all options are retained in InteractionRequested. The
// controller only needs enough information to answer one public decision.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingPermission {
    request_id: AcpRequestId,
    allow_once: Option<String>,
    reject_once: Option<String>,
}
/// The agent's request for a blocking interaction. Detached forms use the
/// session log and ordinary run inputs to receive their answers.
#[derive(Clone, Debug, Serialize, Deserialize)]
enum PendingInteraction {
    Permission(PendingPermission),
    Form {
        request_id: AcpRequestId,
        fields: Vec<harness::InteractionField>,
        /// Choice fields whose own answer goes to a separate note field of the
        /// agent's form, keyed by the choice field.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        notes: BTreeMap<String, FormNote>,
    },
}

/// A choice the agent pairs with a free-form note field. Lightspeed shows it as
/// one choice that accepts an own answer; the answer goes back in the agent's
/// shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FormNote {
    field: String,
    /// The option that stands for "a different answer", when the agent offers one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    other_option: Option<String>,
}

impl From<AcpPermission> for PendingPermission {
    fn from(permission: AcpPermission) -> Self {
        Self {
            allow_once: permission.allow_once().map(str::to_owned),
            reject_once: permission.reject_once().map(str::to_owned),
            request_id: permission.request_id,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    /// The fold of the session log.
    log: ExternalSessionState,
    driver: AcpDriver,
    config: config::Settings,
    /// The live process is loading the recorded conversation; its replay is
    /// retained history and is not imported.
    restoring: bool,
    idle_since: Option<u64>,
    /// Journal position of the live process committed through.
    cursor: u64,
    /// The run whose transcript items may be open in the import state.
    #[serde(skip_serializing_if = "Option::is_none")]
    semantic: Option<SemanticRun>,
    progress: RunProgress,
    interactions: BTreeMap<String, PendingInteraction>,
    steers: BTreeMap<u64, steering::Pending>,
    /// Only explicit ACP refusals authorize another attempt. Losing this
    /// protocol state on a log-only rebuild leaves the original dispatch fenced.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    answer_attempts: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ending: Option<steering::Ending>,
    finished: VecDeque<AgentFinishedRunSummary>,
    failures: VecDeque<AgentAdmissionFailure>,
    operations: crate::SessionOperationReceipts,
    closing: bool,
    warning: Option<String>,
    /// What the live process was started without, until it has answered a
    /// prompt. A failure before that names it, since it may be the reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_note: Option<String>,
}

impl Snapshot {
    /// `reason` of a failure, with the start note if there is one.
    fn explained(&self, reason: String) -> String {
        match &self.start_note {
            Some(note) => format!("{reason} ({note})"),
            None => reason,
        }
    }

    fn record_finished(&mut self, summary: AgentFinishedRunSummary) {
        self.finished.push_back(summary);
        if self.finished.len() > MAX_RETAINED_SUMMARIES {
            self.finished.pop_front();
        }
    }

    fn active_run(&self) -> Option<u64> {
        self.log.active.as_ref().map(|run| run.id)
    }

    fn cwd(&self) -> &str {
        self.log
            .binding
            .as_ref()
            .and_then(|binding| binding.cwd.as_deref())
            .unwrap_or_default()
    }

    /// A run or a preparation is waiting on the agent.
    fn busy(&self) -> bool {
        self.log.active.is_some() || self.config.pending()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SemanticRun {
    run_id: u64,
    instance_id: String,
}

#[workflow]
#[derive(Default)]
pub struct ExternalSessionWorkflow {
    session_id: String,
    state: Snapshot,
    inbox: VecDeque<AgentAdmission>,
    config_requests: VecDeque<crate::SessionOperationRequest>,
    opening_error: Option<String>,
    fatal: Option<String>,
    /// This execution waits for connected workspaces at the end of a run.
    workspace_syncs_enabled: bool,
}

#[workflow_methods]
impl ExternalSessionWorkflow {
    #[run(name = "ExternalSessionWorkflow")]
    pub async fn run(
        ctx: &mut WorkflowContext<Self>,
        args: ExternalSessionArgs,
    ) -> WorkflowResult<()> {
        let mut args = args;
        if ctx.workflow_id() != crate::compose_workflow_id(args.universe_id, &args.session_id) {
            return Err(temporalio_sdk::ApplicationFailure::new(anyhow::anyhow!(
                "external session workflow identity mismatch"
            ))
            .into());
        }
        ctx.state_mut(|w| w.session_id = args.session_id.to_string());
        let mut state = match args.continuation.take() {
            Some(state) => {
                // Preparation receipts live on the signal side from here on.
                ctx.state_mut(|w| w.state.operations = state.operations.clone());
                *state
            }
            None => {
                let request = ExternalOpenRequest {
                    args: args.clone(),
                    observed_at_ms: now(ctx),
                };
                let opened = ctx
                    .execute_activity(
                        WorkflowActivities::external_session_open,
                        request,
                        crate::recovery_poll_activity_options(),
                    )
                    .await
                    .map_err(|error| {
                        let message = super::session::activity_failure_message(&error);
                        ctx.state_mut(|w| w.opening_error = Some(message.clone()));
                        fatal(ctx, anyhow::anyhow!(message))
                    })?;
                let mut state = Snapshot {
                    log: opened.state,
                    ..Snapshot::default()
                };
                instance::recover(ctx, &args, &mut state)
                    .await
                    .map_err(|e| fatal(ctx, e))?;
                // Signals may have recorded receipts while the controller opened.
                state.operations = ctx.state(|w| w.state.operations.clone());
                state
            }
        };
        let outcome = if state.log.closed {
            ctx.state_mut(|w| w.state = state.clone());
            Ok(())
        } else {
            drive(ctx, &mut args, &mut state).await
        };
        if matches!(outcome, Err(temporalio_sdk::WorkflowTermination::Failed(_)))
            && state.log.instance.is_some()
        {
            // A rejected session append cannot be fixed by appending cleanup
            // events. The environment can still stop the process by its durable ID.
            if let Err(error) = instance::stop_process(ctx, &args, &state).await {
                ctx.state_mut(|w| w.state.warning = Some(error.to_string()));
            }
        }
        outcome
    }

    #[signal(name = "submit_admissions")]
    pub fn submit_admissions(
        &mut self,
        _ctx: &mut SyncWorkflowContext<Self>,
        admissions: Vec<AgentAdmission>,
    ) {
        self.inbox.extend(admissions);
    }
    #[signal(name = "prepare_session")]
    pub fn prepare_session(
        &mut self,
        _ctx: &mut SyncWorkflowContext<Self>,
        request: crate::SessionOperationRequest,
    ) {
        if let Ok(receipt) = request.receipt()
            && matches!(self.state.operations.lookup(&receipt), Ok(None))
        {
            if self.state.closing {
                self.state
                    .operations
                    .insert(crate::SessionOperationOutcome {
                        receipt,
                        result: Err(api::AgentApiError::rejected("external session is closing")),
                    });
                return;
            }
            if matches!(
                request.operation,
                crate::SessionOperation::DiscoverExternalOptions
                    | crate::SessionOperation::ConfigureExternal { .. }
            ) {
                self.config_requests.push_back(request);
                return;
            }
            self.state
                .operations
                .insert(crate::SessionOperationOutcome {
                    receipt,
                    result: Err(api::AgentApiError::new(
                        api::AgentApiErrorKind::SessionCapabilityUnavailable,
                        "external sessions do not support core session preparation",
                    )),
                });
        }
    }
    #[query(name = "operation_outcome")]
    pub fn operation_outcome(
        &self,
        _ctx: &WorkflowContextView,
        receipt: crate::SessionOperationReceipt,
    ) -> crate::SessionOperationStatus {
        crate::SessionOperationStatus {
            outcome: self.state.operations.lookup(&receipt),
        }
    }
    #[query(name = "external_config_options")]
    pub fn config_options(&self, _ctx: &WorkflowContextView) -> crate::ExternalConfigOptions {
        self.state
            .config
            .snapshot(&self.state.driver, &self.state.log)
    }
    #[query(name = "status")]
    pub fn status(&self, _ctx: &WorkflowContextView) -> AgentSessionStatus {
        let s = &self.state;
        let initialized = s.log.head.is_some();
        AgentSessionStatus {
            session_id: self.session_id.clone(),
            initialized,
            ready: initialized && !s.closing && !s.log.closed,
            setup_error: self.opening_error.clone().map(api::AgentApiError::rejected),
            pending_admissions: self.inbox.len(),
            pending_submission_ids: self
                .inbox
                .iter()
                .filter_map(|a| {
                    if let harness::CoreAgentCommand::RequestRun(r) = &a.command {
                        r.submission_id.clone()
                    } else {
                        None
                    }
                })
                .collect(),
            pending_tool_batch_unparks: 0,
            active_waits: s.interactions.len(),
            pending_emissions: 0,
            active_run: s.log.active.as_ref().map(|r| AgentActiveRunSummary {
                run_id: r.id,
                status: if r.cancellation_requested {
                    RunStatus::Cancelling
                } else {
                    RunStatus::Running
                },
                submission_id: r.submission_id.clone(),
                active_turn_id: None,
                active_tool_batch_id: None,
            }),
            queued_runs: s
                .log
                .queued
                .iter()
                .map(|r| AgentQueuedRunSummary {
                    run_id: r.id,
                    submission_id: r.submission_id.clone(),
                    input: r.source.input().to_vec(),
                })
                .collect(),
            finished_runs: s.finished.iter().cloned().collect(),
            admission_failures: s.failures.iter().cloned().collect(),
            fatal_error: self.fatal.clone(),
            last_warning: s.warning.clone(),
            bootstrap_failed: self.opening_error.is_some(),
        }
    }
}

fn now(ctx: &Context) -> u64 {
    ctx.workflow_time()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| d.as_millis().try_into().ok())
        .unwrap_or_default()
}
fn fatal(ctx: &Context, error: anyhow::Error) -> temporalio_sdk::ApplicationFailure {
    ctx.state_mut(|w| w.fatal = Some(error.to_string()));
    temporalio_sdk::ApplicationFailure::new(error)
}

/// Append events at the folded head and apply them to the fold.
async fn append(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    events: Vec<ExternalEvent>,
) -> anyhow::Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let timestamp = now(ctx);
    let request = AppendEventsRequest {
        session_id: args.session_id.clone(),
        expected_head: s.log.head.clone(),
        events: events
            .iter()
            .map(|event| event.uncommitted(timestamp))
            .collect::<Result<_, _>>()?,
    };
    let result = ctx
        .execute_activity(
            WorkflowActivities::append_events,
            request,
            crate::activity_options(),
        )
        .await
        .map_err(|error| super::session::append_failure(&error))?;
    if result.entries.len() != events.len() {
        anyhow::bail!("external append receipt does not match its events");
    }
    for (entry, event) in result.entries.iter().zip(&events) {
        s.log.apply(&entry.position, event);
        if let ExternalEvent::InteractionResponded { interaction_id, .. }
        | ExternalEvent::InteractionExpired { interaction_id, .. } = event
        {
            s.answer_attempts.remove(interaction_id);
        }
    }
    Ok(())
}

// A storage failure fences the execution. A transport failure fences the
// generation and tells the caller that its outstanding prompt may have run. A
// conversation the agent cannot load again ends the session's runs for good.
async fn handle(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    result: anyhow::Result<()>,
) -> WorkflowResult<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.is::<instance::ConversationLostError>() => {
            let reason = s.explained(error.to_string());
            instance::conversation_lost(ctx, args, s, reason)
                .await
                .map_err(|e| fatal(ctx, e).into())
        }
        Err(error) if error.is::<instance::GenerationError>() => {
            let reason = s.explained(error.to_string());
            config::failed(ctx, s, &reason);
            instance::lost(ctx, args, s, reason)
                .await
                .map_err(|e| fatal(ctx, e).into())
        }
        Err(error) => Err(fatal(ctx, error).into()),
    }
}

async fn close(ctx: &Context, args: &ExternalSessionArgs, s: &mut Snapshot) -> anyhow::Result<()> {
    ctx.state_mut(|w| {
        w.state.closing = true;
        for request in w.config_requests.drain(..) {
            if let Ok(receipt) = request.receipt()
                && matches!(w.state.operations.lookup(&receipt), Ok(None))
            {
                w.state.operations.insert(crate::SessionOperationOutcome {
                    receipt,
                    result: Err(api::AgentApiError::rejected("external session is closing")),
                });
            }
        }
    });
    config::failed(ctx, s, "external session is closing");
    steering::interrupt(s);
    let interrupted = s.driver.interrupt();
    instance::expire(ctx, args, s, interrupted.facts).await?;
    // An unreachable environment must not keep the session open.
    instance::retire(ctx, args, s).await?;
    if let Some(run) = s.active_run() {
        let outcome = steering::terminal_or(s, Terminal::Cancelled);
        finish(ctx, args, s, run, outcome).await?;
    }
    while let Some(run) = s.log.queued.front().map(|run| run.id) {
        finish(ctx, args, s, run, Terminal::Cancelled).await?;
    }
    append(ctx, args, s, vec![ExternalEvent::Closed {}]).await
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Terminal {
    Completed(String),
    Failed(String),
    Interrupted(String),
    ConversationLost(String),
    Cancelled,
}

/// End an accepted run, active or queued, and tell everyone it promised to.
async fn finish(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    id: u64,
    outcome: Terminal,
) -> anyhow::Result<()> {
    let run = s
        .log
        .run(id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("external run {id} is not open"))?;
    let output = match s.semantic.take() {
        Some(source) if source.run_id == id => {
            instance::seal(ctx, args, s, &source.instance_id, id).await?
        }
        other => {
            s.semantic = other;
            None
        }
    };
    // The answer of the agent is stored by now, so nobody waits for that.
    if s.active_run() == Some(id) && s.progress.prompted {
        workspace_syncs::before_run_end(ctx, args, id).await;
    }
    let (mut event, status) = outcome.event(id);
    let output = if let ExternalEvent::RunCompleted { output_ref, .. } = &mut event {
        *output_ref = output.clone();
        output.map(harness::ContentRef::text)
    } else {
        None
    };
    append(ctx, args, s, vec![event]).await?;
    if s.log.active.is_none() {
        s.progress = RunProgress::default();
    }
    s.record_finished(AgentFinishedRunSummary {
        run_id: id,
        status,
        submission_id: run.submission_id,
        output: output.clone(),
    });
    for intent in run.notify {
        let envelope = harness::EmissionEnvelope::run_terminal(
            args.universe_id,
            args.session_id.clone(),
            s.log.head.as_ref().expect("a terminal was appended").seq,
            intent.token,
            harness::RunId::new(id),
            status,
            output.clone(),
            None,
        );
        if let Err(error) = ctx
            .external_workflow(intent.holder_workflow_id, None)
            .signal(
                crate::AgentSessionWorkflow::deliver_emission,
                super::emission_signal_input(&envelope),
                super::signal_options(),
            )
            .await
        {
            s.warning = Some(error.to_string());
        }
    }
    Ok(())
}

async fn drive(
    ctx: &mut Context,
    args: &mut ExternalSessionArgs,
    state: &mut Snapshot,
) -> WorkflowResult<()> {
    loop {
        // Queries observe only completed controller steps. Signals enqueue independently
        // while an activity is executing. Preparation receipts live on the signal side.
        ctx.state_mut(|w| {
            state.operations = w.state.operations.clone();
            w.state = state.clone();
        });
        if ctx.cancellation_token().is_cancelled() {
            close(ctx, args, state).await.map_err(|e| fatal(ctx, e))?;
            return Err(temporalio_sdk::WorkflowTermination::cancelled());
        }
        if state.closing {
            close(ctx, args, state).await.map_err(|e| fatal(ctx, e))?;
            return Ok(());
        }
        if let Some(admission) = ctx.state(|w| w.inbox.front().cloned()) {
            let result = admissions::admit(ctx, args, state, admission).await;
            handle(ctx, args, state, result).await?;
            ctx.state_mut(|w| {
                w.inbox.pop_front();
            });
            continue;
        }
        if !state.config.pending()
            && let Some(request) = ctx.state_mut(|w| w.config_requests.pop_front())
        {
            let result = config::start(ctx, args, state, request).await;
            handle(ctx, args, state, result).await?;
            continue;
        }
        if (ctx.continue_as_new_suggested()
            || ctx.history_length() >= crate::DEFAULT_CONTINUE_AS_NEW_HISTORY_THRESHOLD)
            && ctx.state(|w| w.config_requests.is_empty())
        {
            state.operations = ctx.state(|w| w.state.operations.clone());
            args.continuation = Some(Box::new(state.clone()));
            ctx.continue_as_new(args.clone(), ContinueAsNewOptions::default())?;
        }
        if !state.busy()
            && let Some(run) = state.log.queued.front().cloned()
        {
            append(
                ctx,
                args,
                state,
                vec![
                    ExternalEvent::RunStarted { run_id: run.id },
                    ExternalEvent::InputCommitted {
                        run_id: run.id,
                        steering_seq: None,
                        input: run.source.input().to_vec(),
                    },
                ],
            )
            .await
            .map_err(|e| fatal(ctx, e))?;
            state.idle_since = None;
            state.progress = RunProgress::default();
            let result = instance::begin(ctx, args, state).await;
            handle(ctx, args, state, result).await?;
            continue;
        }
        if state.busy() {
            let result = if state.log.live_instance().is_some() {
                instance::poll(ctx, args, state).await
            } else {
                Err(instance::generation_error(
                    "external run has no agent process",
                ))
            };
            handle(ctx, args, state, result).await?;
            continue;
        }
        // Idle: no run and no preparation. The process is not polled; the
        // controller waits for work or for its retirement.
        let retirement = if state.log.live_instance().is_some() {
            let now_ms = now(ctx);
            let idle_since = *state.idle_since.get_or_insert(now_ms);
            let limit = millis(if state.log.can_restore {
                timing::RESTORABLE_IDLE_RETIREMENT
            } else {
                timing::NON_RESTORABLE_IDLE_STOP
            });
            let idle = now_ms.saturating_sub(idle_since);
            if idle >= limit {
                let result = instance::retire_idle(ctx, args, state).await;
                handle(ctx, args, state, result).await?;
                continue;
            }
            Some(Duration::from_millis(limit - idle))
        } else {
            None
        };
        wait_for_work(ctx, retirement).await;
    }
}

/// Wait for an admission, a preparation, cancellation or the retirement timer.
async fn wait_for_work(ctx: &Context, retirement: Option<Duration>) {
    let wait = ctx.wait_for_state(|w| !w.inbox.is_empty() || !w.config_requests.is_empty());
    let cancel = ctx.cancelled().fuse();
    pin_mut!(wait, cancel);
    match retirement {
        Some(duration) => {
            let timer = ctx.timer_with_manual_cancellation(duration);
            pin_mut!(timer);
            let fired = select_biased! {
                _ = cancel => false,
                _ = wait => false,
                _ = timer.as_mut().fuse() => true,
            };
            if !fired {
                CancellableFuture::cancel(timer.as_ref().get_ref());
            }
        }
        None => select_biased! {_ = cancel => {}, _ = wait => {}},
    }
}

impl Terminal {
    /// The outcome of a run whose conversation just went with its process:
    /// a turn that did not end on its own fails with the loss. A completed or
    /// cancelled run keeps its outcome.
    fn or_lost(self, lost: bool) -> Terminal {
        match self {
            Terminal::Interrupted(reason) | Terminal::Failed(reason) if lost => {
                Terminal::ConversationLost(reason)
            }
            outcome => outcome,
        }
    }

    fn event(self, id: u64) -> (ExternalEvent, RunStatus) {
        match self {
            Terminal::Completed(stop_reason) => (
                ExternalEvent::RunCompleted {
                    run_id: id,
                    stop_reason,
                    output_ref: None,
                },
                RunStatus::Completed,
            ),
            Terminal::Failed(reason) => (
                ExternalEvent::RunFailed {
                    run_id: id,
                    reason,
                    failure: ExternalRunFailure::Agent,
                },
                RunStatus::Failed,
            ),
            Terminal::ConversationLost(reason) => (
                ExternalEvent::RunFailed {
                    run_id: id,
                    reason,
                    failure: ExternalRunFailure::ConversationLost,
                },
                RunStatus::Failed,
            ),
            Terminal::Interrupted(reason) => (
                ExternalEvent::RunInterrupted { run_id: id, reason },
                RunStatus::Failed,
            ),
            Terminal::Cancelled => (
                ExternalEvent::RunCancelled { run_id: id },
                RunStatus::Cancelled,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::SessionPosition;

    #[test]
    fn controller_state_survives_rollover_with_its_note_fences() {
        let mut snapshot = Snapshot::default();
        snapshot.log.head = Some(SessionPosition {
            seq: harness::EventSeq::new(120),
        });
        snapshot.log.last_agent_message = 45;
        snapshot.log.dispatched_agent_message = 11;
        snapshot.progress.prompted = true;
        let restored: Snapshot =
            serde_json::from_value(serde_json::to_value(snapshot).unwrap()).unwrap();
        assert_eq!(restored.log.dispatched_agent_message, 11);
        assert!(restored.progress.prompted);
        assert!(restored.log.check_agent_message_head(45).is_ok());
        assert_eq!(
            restored.log.check_agent_message_head(44).unwrap_err().kind,
            harness::CommandRejectionKind::RevisionConflict
        );
        assert!(restored.log.check_agent_message_head(121).is_err());
    }

    #[test]
    fn idle_stops_stay_below_the_environment_read_lease() {
        // envd stops a process with no read or send for 30 minutes.
        assert!(timing::NON_RESTORABLE_IDLE_STOP < Duration::from_secs(30 * 60));
        assert!(timing::RESTORABLE_IDLE_RETIREMENT < timing::NON_RESTORABLE_IDLE_STOP);
    }

    #[test]
    fn a_turn_cut_short_with_its_conversation_fails_as_a_conversation_loss() {
        let lost = |outcome: Terminal| outcome.or_lost(true).event(4).0;
        for cut in [
            Terminal::Interrupted("gone".into()),
            Terminal::Failed("gone".into()),
        ] {
            assert_eq!(
                lost(cut),
                ExternalEvent::RunFailed {
                    run_id: 4,
                    reason: "gone".into(),
                    failure: ExternalRunFailure::ConversationLost,
                }
            );
        }
        // A turn that ended on its own, or a user cancel, keeps its outcome.
        assert!(matches!(
            lost(Terminal::Completed("end_turn".into())),
            ExternalEvent::RunCompleted { .. }
        ));
        assert_eq!(
            lost(Terminal::Cancelled),
            ExternalEvent::RunCancelled { run_id: 4 }
        );
        assert!(matches!(
            Terminal::Interrupted("restart".into())
                .or_lost(false)
                .event(4)
                .0,
            ExternalEvent::RunInterrupted { .. }
        ));
    }

    #[test]
    fn a_conversation_loss_fails_the_run_with_its_typed_reason() {
        let (event, status) = Terminal::ConversationLost("gone".into()).event(3);
        assert_eq!(status, RunStatus::Failed);
        assert_eq!(
            event,
            ExternalEvent::RunFailed {
                run_id: 3,
                reason: "gone".into(),
                failure: ExternalRunFailure::ConversationLost,
            }
        );
    }
}
