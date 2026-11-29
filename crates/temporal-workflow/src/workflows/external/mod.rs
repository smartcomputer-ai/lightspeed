//! Session controller for a locally configured harness. It owns the public
//! run queue, the ACP generation, and the committed environment journal cursor.
mod admissions;
mod config;
mod instance;
mod steering;

use std::{
    collections::{BTreeMap, VecDeque},
    time::UNIX_EPOCH,
};

use super::WorkflowContextExt;
use crate::{
    AgentActiveRunSummary, AgentAdmission, AgentAdmissionFailure, AgentFinishedRunSummary,
    AgentQueuedRunSummary, AgentSessionStatus, AppendEventsRequest, ExternalOpenRequest,
    ExternalSessionArgs, WorkflowActivities,
};
use futures::{FutureExt, pin_mut, select_biased};
use harness::{
    RunSource, RunStatus, SessionPosition, SubmissionId,
    external::{
        ExternalEvent,
        acp::{AcpDriver, AcpPermission, AcpRequestId},
    },
};
use serde::{Deserialize, Serialize};
use temporalio_macros::{workflow, workflow_methods};
use temporalio_sdk::{
    ContinueAsNewOptions, SyncWorkflowContext, WorkflowContext, WorkflowContextView, WorkflowResult,
};

type Context = WorkflowContext<ExternalSessionWorkflow>;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Run {
    id: u64,
    submission: Option<SubmissionId>,
    source: RunSource,
    notify: Vec<harness::RunTerminalNotifyIntent>,
    prompted: bool,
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
impl From<AcpPermission> for PendingPermission {
    fn from(permission: AcpPermission) -> Self {
        let offered = |kind: &str| {
            permission
                .options
                .iter()
                .find(|o| o.kind == kind)
                .map(|o| o.option_id.clone())
        };
        Self {
            request_id: permission.request_id,
            allow_once: offered("allow_once"),
            reject_once: offered("reject_once"),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    head: Option<SessionPosition>,
    cwd: String,
    next_run: u64,
    next_permission: u64,
    generation: u64,
    instance: Option<String>,
    driver: AcpDriver,
    #[serde(default)]
    config: config::Settings,
    conversation: Option<String>,
    can_restore: bool,
    restoring: bool,
    idle_since: Option<u64>,
    cursor: u64,
    /// Highest committed note and highest note assigned to a prompt dispatch.
    /// Note content stays in the session log across workflow rollovers.
    #[serde(default)]
    last_agent_message: u64,
    #[serde(default)]
    dispatched_agent_message: u64,
    // Set only by new import results; old recorded activities replay their original appends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    semantic: Option<SemanticRun>,
    active: Option<Run>,
    queued: VecDeque<Run>,
    permissions: BTreeMap<String, PendingPermission>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    steers: BTreeMap<u64, steering::Pending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ending: Option<steering::Ending>,
    finished: VecDeque<AgentFinishedRunSummary>,
    failures: VecDeque<AgentAdmissionFailure>,
    operations: crate::SessionOperationReceipts,
    closing: bool,
    warning: Option<String>,
}

impl Snapshot {
    fn check_agent_message_head(&self, observed: u64) -> Result<(), harness::CommandRejection> {
        // The sender reads the recipient head before looking for a keyed receipt.
        // An intervening note can invalidate that read. Agent output cannot.
        let head = self.head.as_ref().map_or(0, |head| head.seq.as_u64());
        if (self.last_agent_message..=head).contains(&observed) {
            Ok(())
        } else {
            let revision = if observed > head {
                head
            } else {
                self.last_agent_message
            };
            Err(harness::CommandRejection::context_revision_conflict(
                observed, revision,
            ))
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SemanticRun {
    run_id: u64,
    instance_id: String,
    cursor: u64,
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
        let mut state = args
            .continuation
            .take()
            .map(|state| *state)
            .unwrap_or_default();
        ctx.state_mut(|w| w.session_id = args.session_id.to_string());
        ctx.state_mut(|w| w.state.operations = state.operations.clone());
        if state.head.is_none() {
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
            state.cwd = opened.cwd;
            state.head = Some(opened.head);
            state.config.revision = u64::from(!args.options.is_empty());
            state.config.overrides = std::mem::take(&mut args.options);
        }
        let outcome = drive(ctx, &mut args, &mut state).await;
        if matches!(outcome, Err(temporalio_sdk::WorkflowTermination::Failed(_)))
            && state.instance.is_some()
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
        self.state.config.snapshot(&self.state.driver)
    }
    #[query(name = "status")]
    pub fn status(&self, _ctx: &WorkflowContextView) -> AgentSessionStatus {
        let s = &self.state;
        AgentSessionStatus {
            session_id: self.session_id.clone(),
            initialized: s.head.is_some(),
            ready: s.head.is_some() && !s.closing,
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
            active_waits: s.permissions.len(),
            pending_emissions: 0,
            active_run: s.active.as_ref().map(|r| AgentActiveRunSummary {
                run_id: r.id,
                status: if r.cancel_at.is_some() {
                    RunStatus::Cancelling
                } else {
                    RunStatus::Running
                },
                submission_id: r.submission.clone(),
                active_turn_id: None,
                active_tool_batch_id: None,
            }),
            queued_runs: s
                .queued
                .iter()
                .map(|r| AgentQueuedRunSummary {
                    run_id: r.id,
                    submission_id: r.submission.clone(),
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
        expected_head: s.head.clone(),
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
    s.head = Some(
        result
            .entries
            .last()
            .ok_or_else(|| anyhow::anyhow!("missing external append receipt"))?
            .position
            .clone(),
    );
    Ok(())
}

// A storage failure fences the execution. A transport failure fences the
// generation and tells the caller that its outstanding prompt may have run.
async fn handle(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    result: anyhow::Result<()>,
) -> WorkflowResult<()> {
    if let Err(error) = result {
        if error.is::<instance::GenerationError>() {
            config::failed(ctx, s, &error.to_string());
            instance::lost(ctx, args, s, error.to_string())
                .await
                .map_err(|e| fatal(ctx, e))?;
        } else {
            return Err(fatal(ctx, error).into());
        }
    }
    Ok(())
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
    instance::stop(ctx, args, s).await?;
    if let Some(run) = s.active.take() {
        let outcome = steering::terminal_or(s, Terminal::Cancelled);
        finish(ctx, args, s, run, outcome).await?;
    }
    while let Some(run) = s.queued.pop_front() {
        finish(ctx, args, s, run, Terminal::Cancelled).await?;
    }
    append(ctx, args, s, vec![ExternalEvent::Closed {}]).await
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Terminal {
    Completed(String),
    Failed(String),
    Interrupted(String),
    Cancelled,
}

async fn finish(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    run: Run,
    outcome: Terminal,
) -> anyhow::Result<()> {
    let id = run.id;
    let output = if s
        .semantic
        .as_ref()
        .is_some_and(|source| source.run_id == id)
    {
        let source = s.semantic.take().unwrap();
        instance::commit(
            ctx,
            args,
            s,
            &source.instance_id,
            Some(id),
            source.cursor,
            source.cursor,
            true,
            instance::CommitBoundary::Finalized,
            None,
        )
        .await?
    } else {
        None
    };
    let (mut event, status) = outcome.event(id);
    let output = if let ExternalEvent::RunCompleted { output_ref, .. } = &mut event {
        *output_ref = output.clone();
        output.map(harness::ContentRef::text)
    } else {
        None
    };
    append(ctx, args, s, vec![event]).await?;
    s.finished.push_back(AgentFinishedRunSummary {
        run_id: id,
        status,
        submission_id: run.submission,
        output: output.clone(),
    });
    if s.finished.len() > 256 {
        s.finished.pop_front();
    }
    for intent in run.notify {
        let envelope = harness::EmissionEnvelope::run_terminal(
            args.universe_id,
            args.session_id.clone(),
            s.head.as_ref().unwrap().seq,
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
        if state.active.is_none()
            && !state.config.pending()
            && let Some(run) = state.queued.pop_front()
        {
            append(
                ctx,
                args,
                state,
                vec![ExternalEvent::RunStarted { run_id: run.id }],
            )
            .await
            .map_err(|e| fatal(ctx, e))?;
            state.idle_since = None;
            state.active = Some(run);
            let result = instance::begin(ctx, args, state).await;
            handle(ctx, args, state, result).await?;
            continue;
        }
        if state.instance.is_some() {
            if state.active.is_none()
                && !state.config.pending()
                && idle_retirement_due(state, now(ctx))
            {
                let result = instance::stop(ctx, args, state).await;
                handle(ctx, args, state, result).await?;
                continue;
            }
            let result = instance::poll(ctx, args, state).await;
            handle(ctx, args, state, result).await?;
            continue;
        }
        let wait = ctx.wait_for_state(|w| !w.inbox.is_empty() || !w.config_requests.is_empty());
        let cancel = ctx.cancelled().fuse();
        pin_mut!(wait, cancel);
        select_biased! {_=cancel=>{},_=wait=>{}}
    }
}

fn idle_retirement_due(s: &mut Snapshot, now_ms: u64) -> bool {
    let idle_since = *s.idle_since.get_or_insert(now_ms);
    s.can_restore && now_ms.saturating_sub(idle_since) >= 60_000
}

impl Terminal {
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
                ExternalEvent::RunFailed { run_id: id, reason },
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
    #[test]
    fn note_fences_survive_rollover_and_ignore_unrelated_stream_updates() {
        let snapshot = Snapshot {
            head: Some(SessionPosition {
                seq: harness::EventSeq::new(120),
            }),
            last_agent_message: 45,
            dispatched_agent_message: 11,
            ..Snapshot::default()
        };
        let restored: Snapshot =
            serde_json::from_value(serde_json::to_value(snapshot).unwrap()).unwrap();
        assert_eq!(restored.dispatched_agent_message, 11);
        assert!(restored.check_agent_message_head(45).is_ok());
        assert_eq!(
            restored.check_agent_message_head(44).unwrap_err().kind,
            harness::CommandRejectionKind::RevisionConflict
        );
        assert!(restored.check_agent_message_head(121).is_err());
    }
    #[test]
    fn retire_only_a_resumable_instance_after_the_idle_grace() {
        let mut s = Snapshot::default();
        assert!(!idle_retirement_due(&mut s, 1));
        assert!(!idle_retirement_due(&mut s, 120_001));
        s.can_restore = true;
        s.idle_since = None;
        assert!(!idle_retirement_due(&mut s, 200_000));
        assert!(!idle_retirement_due(&mut s, 259_999));
        assert!(idle_retirement_due(&mut s, 260_000));
    }
}
