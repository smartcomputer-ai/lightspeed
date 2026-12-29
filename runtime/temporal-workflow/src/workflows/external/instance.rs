use super::*;
use crate::{
    ExternalPositionRequest, ExternalPumpRequest, ExternalPumpResult, ExternalSealRequest,
    ExternalTransportOperation as Operation, ExternalTransportRequest,
};
use acp::{AcpCommand, AcpFact, AcpMethod};
use harness::{RunSource, external::ExternalInteractionOption};
use sha2::{Digest, Sha256};
use std::fmt::{Display, Formatter};

/// The agent process can no longer be driven, or a command's outcome is
/// unknown. The controller fences the process and ends the active run.
#[derive(Debug)]
pub(super) struct GenerationError(String);
impl Display for GenerationError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for GenerationError {}
pub(super) fn generation_error(e: impl Display) -> anyhow::Error {
    GenerationError(e.to_string()).into()
}

/// The agent's recorded conversation cannot be loaded again. Final: the run
/// fails with this reason and later runs are refused with it.
#[derive(Debug)]
pub(super) struct ConversationLostError(String);
impl Display for ConversationLostError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ConversationLostError {}
fn conversation_lost_error(reason: impl Display) -> anyhow::Error {
    ConversationLostError(reason.to_string()).into()
}

pub(super) fn conversation_lost_api_error(reason: &str) -> api::AgentApiError {
    api::AgentApiError::new(api::AgentApiErrorKind::ConversationLost, reason)
}

const RESTART_REASON: &str =
    "the session's controller restarted; the outcome of the agent's turn is unknown";
const IDLE_STOP_REASON: &str =
    "the agent cannot load its conversation again and its idle process was stopped";
const ENDED_REASON: &str = "the agent cannot load its conversation again and its process ended";
const NO_LOAD_REASON: &str = "the agent no longer advertises conversation loading";
/// Most pumps one probe of an idle process runs.
const PROBE_PUMPS: usize = 8;

async fn transport_to(
    ctx: &Context,
    args: &ExternalSessionArgs,
    instance_id: &str,
    operation: Operation,
) -> anyhow::Result<Option<crate::ExternalStartReport>> {
    let request = ExternalTransportRequest {
        environment_id: args.environment_id.clone(),
        instance_id: instance_id.to_owned(),
        operation,
    };
    ctx.execute_activity(
        WorkflowActivities::external_session_transport,
        request,
        crate::external_environment_activity_options(),
    )
    .await
    .map_err(|e| generation_error(super::super::session::activity_failure_message(&e)))
}

async fn transport(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &Snapshot,
    operation: Operation,
) -> anyhow::Result<()> {
    let instance_id = s
        .log
        .live_instance()
        .ok_or_else(|| generation_error("missing live agent instance"))?
        .to_owned();
    transport_to(ctx, args, &instance_id, operation)
        .await
        .map(drop)
}

/// Continue a controller started for a session with history. It never resumes
/// the agent's own turn: an in-flight run ends interrupted and a possibly live
/// process is stopped by its recorded id. The next run starts a fresh process
/// that loads the recorded conversation.
pub(super) async fn recover(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    if s.log.closed {
        return Ok(());
    }
    if let Some(instance) = s.log.instance.clone() {
        // The import may be ahead of anything the log shows.
        let position = position(ctx, args, &instance.id, 0).await?;
        s.cursor = position.cursor;
        s.log.head = position.head;
        // A process that had not bound the recorded conversation yet was
        // loading it: what it wrote is a replay, never new content.
        s.restoring = restoring_on_recovery(&s.log);
        if let Some(run) = s.active_run() {
            // A bound process may have been prompted for the run, so what it
            // wrote before the stop belongs to the run.
            s.progress.prompted = instance.bound;
            s.semantic = Some(SemanticRun {
                run_id: run,
                instance_id: instance.id,
            });
        }
    }
    retire(ctx, args, s).await?;
    let lost = record_unrestorable_loss(ctx, args, s, ENDED_REASON).await?;
    if let Some(run) = s.active_run() {
        let events = s
            .log
            .pending_interactions_of(run)
            .map(|id| ExternalEvent::InteractionExpired {
                run_id: run,
                interaction_id: id.to_owned(),
            })
            .collect();
        append(ctx, args, s, events).await?;
        let outcome = Terminal::Interrupted(RESTART_REASON.into()).or_lost(lost);
        finish(ctx, args, s, run, outcome).await?;
    }
    Ok(())
}

/// Whether the recorded process was loading the recorded conversation.
fn restoring_on_recovery(log: &harness::external::ExternalSessionState) -> bool {
    log.conversation.is_some()
        && log
            .instance
            .as_ref()
            .is_some_and(|instance| !instance.bound)
}

/// Whether the agent's conversation went with a process that is no longer
/// driven: one whose agent cannot load it again and that stopped or was
/// given up on. The loss is recorded once.
fn loses_conversation(log: &harness::external::ExternalSessionState) -> bool {
    log.conversation.is_some()
        && !log.can_restore
        && log.conversation_lost.is_none()
        && log.live_instance().is_none()
}

/// Record the loss of a conversation its process took with it, so later runs
/// are refused at admission. True when this recorded it.
async fn record_unrestorable_loss(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    reason: &str,
) -> anyhow::Result<bool> {
    if !loses_conversation(&s.log) {
        return Ok(false);
    }
    append(
        ctx,
        args,
        s,
        vec![ExternalEvent::ConversationLost {
            reason: reason.to_owned(),
        }],
    )
    .await?;
    Ok(true)
}

pub(super) async fn begin(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    if let Some(reason) = &s.log.conversation_lost {
        return Err(conversation_lost_error(reason));
    }
    let mut stop_abandoned = true;
    if s.log.live_instance().is_some() {
        // An idle process is not polled. Find out whether it is still there
        // before handing it the next prompt.
        match probe(ctx, args, s).await {
            Ok(()) if s.log.live_instance().is_some() => return config::ready(ctx, args, s).await,
            Ok(()) => {}
            Err(error) if error.is::<GenerationError>() => {
                s.warning = Some(error.to_string());
                abandon(ctx, args, s, error.to_string()).await?;
                retire(ctx, args, s).await?;
                stop_abandoned = false;
            }
            Err(error) => return Err(error),
        }
    }
    if s.log.conversation.is_some() && !s.log.can_restore {
        return Err(conversation_lost_error(ENDED_REASON));
    }
    if stop_abandoned && let Some(abandoned) = s.log.instance.clone() {
        // A process given up on may still run. Stop it by its recorded id
        // before launching its successor; failing that, the environment's
        // read lease stops it.
        match transport_to(ctx, args, &abandoned.id, Operation::Stop).await {
            Ok(_) => {
                append(
                    ctx,
                    args,
                    s,
                    vec![ExternalEvent::InstanceStopped {
                        instance_id: abandoned.id,
                    }],
                )
                .await?;
            }
            Err(error) => s.warning = Some(error.to_string()),
        }
    }
    // The successor's first commit drops every other process's import state,
    // so whatever an earlier process left open is committed first.
    if let Some(earlier) = s.semantic.take() {
        seal(ctx, args, s, &earlier.instance_id, earlier.run_id).await?;
    }
    let generation = s
        .log
        .generation
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("agent generations exhausted"))?;
    let digest = hex::encode(Sha256::digest(ctx.workflow_id().as_bytes()));
    let instance_id = format!("ls-{digest}-{generation}");
    append(
        ctx,
        args,
        s,
        vec![ExternalEvent::InstanceStarted {
            instance_id: instance_id.clone(),
        }],
    )
    .await?;
    s.cursor = 0;
    s.restoring = false;
    s.driver = AcpDriver::default();
    s.interactions.clear();
    s.start_note = None;
    let report = transport_to(
        ctx,
        args,
        &instance_id,
        Operation::Start {
            agent_id: args.agent_id.clone(),
            cwd: s.cwd().to_owned(),
        },
    )
    .await?;
    if let Some(note) = report.and_then(|report| report.note()) {
        s.warning = Some(note.clone());
        s.start_note = Some(note);
    }
    let command = s.driver.initialize().map_err(generation_error)?;
    send(ctx, args, s, command, None, None, None).await
}

pub(super) async fn send(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    command: AcpCommand,
    prompt: Option<RunSource>,
    agent_messages: Option<harness::external::ExternalAgentMessageDispatch>,
    submission_id: Option<harness::SubmissionId>,
) -> anyhow::Result<()> {
    let instance_id = s
        .log
        .live_instance()
        .ok_or_else(|| generation_error("command has no external generation"))?
        .to_owned();
    // The dispatch records the notes it carries before the send. A pipe
    // failure can leave execution uncertain, and a later run must not blindly
    // replay notes from an attempted prompt into the same restored conversation.
    append(
        ctx,
        args,
        s,
        vec![ExternalEvent::CommandDispatched {
            steering_input: submission_id
                .as_ref()
                .and(prompt.as_ref())
                .map(|source| source.input().to_vec()),
            submission_id,
            run_id: s.active_run(),
            operation_id: command.operation_id.clone(),
            agent_messages,
            instance_id,
        }],
    )
    .await?;
    transport(ctx, args, s, Operation::Send { command, prompt }).await
}

pub(super) async fn prompt(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    let run = s
        .log
        .active
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("external prompt without an active run"))?;
    let run_id = run.id;
    let mut source = run.source.clone();
    let mut driver = s.driver.clone();
    let command = driver.prompt().map_err(generation_error)?;
    let mut dispatch = None;
    // Older histories scheduled preparation only for pending agent messages.
    if ctx.patched("external-prompt-identity-v1")
        || s.log.last_agent_message > s.log.dispatched_agent_message
    {
        let request = crate::ExternalPromptNotesRequest {
            previous_identity: s.log.dispatched_identity.clone(),
            session_id: args.session_id.clone(),
            environment_id: args.environment_id.clone(),
            after: s.log.dispatched_agent_message,
            through: s.log.last_agent_message,
            command: command.clone(),
            source: source.clone(),
        };
        let prepared = ctx
            .execute_activity(
                WorkflowActivities::external_session_prompt_notes,
                request,
                crate::recovery_poll_activity_options(),
            )
            .await
            .map_err(|e| generation_error(super::super::session::activity_failure_message(&e)))?;
        if let Some(reason) = prepared.not_ready {
            // Nothing is wrong with the agent, so it keeps its process and its
            // conversation for the next run.
            let reason = format!("the turn did not start: {reason}");
            return finish(ctx, args, s, run_id, Terminal::Failed(reason)).await;
        }
        let RunSource::Input { input } = &mut source else {
            return Err(generation_error(
                "external prompt requires a prepared input",
            ));
        };
        let mut entries = prepared.entries;
        entries.append(input);
        *input = entries;
        dispatch = prepared.dispatch;
        if let Some(notes) = &dispatch {
            if let Some(warning) = notes.warning() {
                s.warning = Some(warning);
            }
            if let Some(identity) = &notes.identity {
                input.push(harness::ContextEntryInput {
                    kind: harness::ContextEntryKind::Catalog {
                        title: "Session identity".into(),
                    },
                    content: harness::ContentRef::text(identity.clone()),
                    preview: None,
                    origin: None,
                    provenance_ref: None,
                    token_estimate: None,
                });
            }
        }
    }
    s.driver = driver;
    s.progress.prompted = true;
    send(ctx, args, s, command, Some(source), dispatch, None).await
}

/// Commit the run's open transcript items from the import state.
pub(super) async fn seal(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    instance_id: &str,
    run_id: u64,
) -> anyhow::Result<Option<harness::BlobRef>> {
    let request = ExternalSealRequest {
        session_id: args.session_id.clone(),
        instance_id: instance_id.to_owned(),
        run_id,
        expected_head: s.log.head.clone(),
        observed_at_ms: now(ctx),
    };
    let result = ctx
        .execute_activity(
            WorkflowActivities::external_session_seal,
            request,
            crate::activity_options(),
        )
        .await
        .map_err(|e| anyhow::anyhow!(super::super::session::activity_failure_message(&e)))?;
    s.log.head = result.head;
    Ok(result.output)
}

/// Where an instance's import stands. Store only.
async fn position(
    ctx: &Context,
    args: &ExternalSessionArgs,
    instance_id: &str,
    cursor: u64,
) -> anyhow::Result<ExternalPumpResult> {
    ctx.execute_activity(
        WorkflowActivities::external_session_position,
        ExternalPositionRequest {
            session_id: args.session_id.clone(),
            instance_id: instance_id.to_owned(),
            cursor,
        },
        crate::activity_options(),
    )
    .await
    .map_err(|e| anyhow::anyhow!(super::super::session::activity_failure_message(&e)))
}

fn pump_request(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &Snapshot,
    instance_id: &str,
    run_id: Option<u64>,
    interpret: bool,
    wait_ms: u64,
) -> ExternalPumpRequest {
    ExternalPumpRequest {
        session_id: args.session_id.clone(),
        environment_id: args.environment_id.clone(),
        instance_id: instance_id.to_owned(),
        run_id,
        cursor: s.cursor,
        expected_head: s.log.head.clone(),
        // Descriptors enter history on observations only. Polls on a quiet
        // run and streamed text carry only ACP correlation state.
        driver: interpret.then(|| {
            let mut driver = s.driver.clone();
            driver.clear_config_checkpoint();
            driver
        }),
        replaying: s.restoring,
        wait_ms,
        observed_at_ms: now(ctx),
    }
}

/// An import failure the store caused is not the environment's fault: it
/// fences the execution, not just the process.
fn pump_failure(error: &temporalio_sdk::ActivityExecutionError) -> anyhow::Error {
    let message = super::super::session::activity_failure_message(error);
    if super::super::session::activity_failure_has_type(
        error,
        crate::EXTERNAL_IMPORT_STORE_REJECTED_ERROR_TYPE,
    ) {
        anyhow::anyhow!(message)
    } else {
        generation_error(message)
    }
}

/// Run the journal pump while a run or a preparation waits on the agent.
pub(super) async fn poll(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    let now_ms = now(ctx);
    let steer_budget = steering::remaining_ms(s, now_ms);
    if steer_budget == Some(0) {
        return Err(generation_error(
            "external steering acknowledgement timed out after prompt completion",
        ));
    }
    let config_budget = s.config.remaining_ms(now_ms);
    if config_budget == Some(0) {
        return Err(generation_error(
            "external agent timed out preparing session configuration",
        ));
    }
    let cancel_budget = s.progress.cancel_at.map(|started| {
        millis(timing::CANCEL_ESCALATION).saturating_sub(now_ms.saturating_sub(started))
    });
    if cancel_budget == Some(0) {
        return cancel_and_stop(ctx, args, s).await;
    }
    let instance_id = s
        .log
        .live_instance()
        .ok_or_else(|| generation_error("external run missing its generation"))?
        .to_owned();
    // Every deadline bounds the pump's wait. A pump that outlives it, as
    // while the environment does not answer and the pump retries, is
    // preempted by a timer, so the deadline fires anyway.
    let deadline = [steer_budget, config_budget, cancel_budget]
        .into_iter()
        .flatten()
        .min();
    let wait_ms = deadline.map_or(millis(timing::POLL_WAIT), |budget| {
        budget.min(millis(timing::POLL_WAIT))
    });
    let run_id = s.active_run();
    let request = pump_request(ctx, args, s, &instance_id, run_id, true, wait_ms);
    let activity = ctx.execute_activity(
        WorkflowActivities::external_session_pump,
        request,
        crate::external_pump_activity_options(Duration::from_millis(wait_ms)),
    );
    let pending = ctx.wait_for_state(|w| {
        !w.inbox.is_empty() || (!w.state.config.pending() && !w.config_requests.is_empty())
    });
    let cancelled = ctx.cancelled().fuse();
    pin_mut!(activity, pending, cancelled);
    let finished = match deadline {
        Some(budget) => {
            let timer = ctx.timer_with_manual_cancellation(
                Duration::from_millis(budget) + timing::DEADLINE_GRACE,
            );
            pin_mut!(timer);
            let mut overdue = false;
            let finished = select_biased! {
                result = activity.as_mut().fuse() => Some(result),
                _ = pending => None,
                _ = cancelled => None,
                _ = timer.as_mut().fuse() => {
                    overdue = true;
                    None
                }
            };
            if !overdue {
                CancellableFuture::cancel(timer.as_ref().get_ref());
            }
            finished
        }
        None => select_biased! {
            result = activity.as_mut().fuse() => Some(result),
            _ = pending => None,
            _ = cancelled => None,
        },
    };
    let preempted = finished.is_none();
    let result = match finished {
        Some(result) => result,
        None => {
            // The pump returns what it committed when cancelled. Nothing is
            // appended until it has.
            CancellableFuture::cancel(activity.as_ref().get_ref());
            activity.as_mut().await
        }
    };
    match result {
        Ok(result) => apply(ctx, args, s, &instance_id, run_id, result).await,
        Err(error) => {
            let failure = pump_failure(&error);
            if !failure.is::<GenerationError>() {
                return Err(failure);
            }
            // The pump may have committed pages, or a control frame, before
            // it ended without a result.
            let position = position(ctx, args, &instance_id, s.cursor).await?;
            apply(ctx, args, s, &instance_id, run_id, position).await?;
            if preempted { Ok(()) } else { Err(failure) }
        }
    }
}

/// Read what an idle process wrote, without importing it, through the end of
/// its journal: the next run imports only what follows its own prompt. An
/// idle process that keeps writing is read for a bounded number of pages.
async fn probe(ctx: &Context, args: &ExternalSessionArgs, s: &mut Snapshot) -> anyhow::Result<()> {
    for _ in 0..PROBE_PUMPS {
        let Some(instance_id) = s.log.live_instance().map(str::to_owned) else {
            return Ok(());
        };
        let before = s.cursor;
        let request = pump_request(ctx, args, s, &instance_id, None, true, 0);
        let result = ctx
            .execute_activity(
                WorkflowActivities::external_session_pump,
                request,
                crate::external_pump_activity_options(Duration::ZERO),
            )
            .await
            .map_err(|e| pump_failure(&e))?;
        let stopped = result.stop.control.is_some() || result.stop.lost.is_some();
        apply(ctx, args, s, &instance_id, None, result).await?;
        if stopped || s.cursor == before {
            return Ok(());
        }
    }
    Ok(())
}

/// Take in what a pump committed and act on the control frame it stopped at.
async fn apply(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    instance_id: &str,
    run_id: Option<u64>,
    result: ExternalPumpResult,
) -> anyhow::Result<()> {
    imported(ctx, args, s, instance_id, run_id, &result).await?;
    if let Some(control) = result.stop.control {
        let mut driver = control.driver;
        driver.inherit_config_options(&mut s.driver);
        s.driver = driver;
        for fact in control.facts {
            act(ctx, args, s, instance_id, fact).await?;
        }
        for command in control.commands {
            send(ctx, args, s, command, None, None, None).await?;
        }
    }
    if let Some(reason) = result.stop.lost {
        return Err(generation_error(reason));
    }
    Ok(())
}

/// Take in a pump's cursor and head. The pump appends only transcript items
/// and gaps, which move nothing in the fold but its head. A run whose items
/// were open under an earlier process has those sealed first.
async fn imported(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    instance_id: &str,
    run_id: Option<u64>,
    result: &ExternalPumpResult,
) -> anyhow::Result<()> {
    let advanced = result.cursor > s.cursor;
    s.cursor = result.cursor;
    s.log.head = result.head.clone();
    if let Some(run_id) = run_id.filter(|_| advanced) {
        if let Some(earlier) = s
            .semantic
            .take_if(|earlier| earlier.instance_id != instance_id || earlier.run_id != run_id)
        {
            seal(ctx, args, s, &earlier.instance_id, earlier.run_id).await?;
        }
        s.semantic = Some(SemanticRun {
            run_id,
            instance_id: instance_id.to_owned(),
        });
    }
    Ok(())
}

async fn open_conversation(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    s.restoring = s.log.conversation.is_some();
    let conversation = s.log.conversation.clone();
    let cwd = s.cwd().to_owned();
    let command = s
        .driver
        .open(&cwd, conversation.as_deref())
        .map_err(|error| match error {
            acp::AcpError::Unsupported(_) if conversation.is_some() => {
                conversation_lost_error(NO_LOAD_REASON)
            }
            error => generation_error(error),
        })?;
    send(ctx, args, s, command, None, None, None).await
}

async fn act(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    instance_id: &str,
    fact: AcpFact,
) -> anyhow::Result<()> {
    match fact {
        AcpFact::Initialized { load_session, .. } => {
            let supports_steering = s.driver.supports_steering();
            append(
                ctx,
                args,
                s,
                vec![ExternalEvent::CapabilitiesNegotiated {
                    instance_id: instance_id.to_owned(),
                    load_session,
                    supports_steering,
                }],
            )
            .await?;
            open_conversation(ctx, args, s).await?;
        }
        AcpFact::Authenticated => open_conversation(ctx, args, s).await?,
        AcpFact::ConversationBound {
            session_id,
            restored,
        } => {
            s.restoring = false;
            append(
                ctx,
                args,
                s,
                vec![ExternalEvent::ConversationBound {
                    instance_id: instance_id.to_owned(),
                    conversation_id: session_id,
                    restored,
                }],
            )
            .await?;
            config::ready(ctx, args, s).await?;
        }
        AcpFact::ConfigOptionSet => config::ready(ctx, args, s).await?,
        AcpFact::PermissionRequested(permission) => {
            let run = s
                .active_run()
                .ok_or_else(|| generation_error("unexpected permission without an active run"))?;
            let id = next_interaction_id(s)?;
            let event = ExternalEvent::InteractionRequested {
                run_id: run,
                interaction_id: id.clone(),
                kind: harness::InteractionKind::Approval,
                blocking: true,
                subject: permission
                    .title
                    .clone()
                    .unwrap_or_else(|| permission.tool_call_id.clone()),
                options: permission
                    .options
                    .iter()
                    .map(|o| ExternalInteractionOption {
                        option_id: o.option_id.clone(),
                        name: o.name.clone(),
                        kind: o.kind.clone(),
                    })
                    .collect(),
                fields: Vec::new(),
            };
            s.interactions
                .insert(id, PendingInteraction::Permission(permission.into()));
            append(ctx, args, s, vec![event]).await?;
        }
        AcpFact::ElicitationRequested(form) => {
            let run = s
                .active_run()
                .ok_or_else(|| generation_error("unexpected form without an active run"))?;
            let (fields, notes) = form_fields(form.fields);
            // Codex's async form says only how it is delivered; its questions
            // are the field titles.
            let titles = fields
                .iter()
                .filter_map(|field| field.title.clone())
                .collect::<Vec<_>>();
            let message = match titles.as_slice() {
                [title] if form.detached && titles.len() == fields.len() => title.clone(),
                [_, _, ..] if form.detached && titles.len() == fields.len() => {
                    "Please answer these questions.".to_owned()
                }
                _ if form.message.trim().is_empty() => "The agent asks for input.".to_owned(),
                _ => form.message,
            };
            let open_questions = s
                .log
                .pending_interactions
                .values()
                .filter(|pending| !pending.blocking)
                .count();
            let acceptable = harness::validate_interaction_message(&message)
                .and_then(|()| harness::validate_interaction_fields(&fields))
                .is_ok()
                && (!form.detached || open_questions < harness::MAX_OPEN_INTERACTIONS);
            if !acceptable {
                // A form Lightspeed cannot present is dismissed; the agent
                // still has its question in the transcript.
                let command = s
                    .driver
                    .respond_elicitation(&form.request_id, acp::AcpElicitationResponse::Cancel)
                    .map_err(generation_error)?;
                send(ctx, args, s, command, None, None, None).await?;
                return Ok(());
            }
            let id = next_interaction_id(s)?;
            let event = ExternalEvent::InteractionRequested {
                run_id: run,
                interaction_id: id.clone(),
                kind: harness::InteractionKind::Input,
                blocking: !form.detached,
                subject: message,
                options: Vec::new(),
                fields: fields.clone(),
            };
            if !form.detached {
                s.interactions.insert(
                    id,
                    PendingInteraction::Form {
                        request_id: form.request_id,
                        fields,
                        notes,
                    },
                );
            }
            append(ctx, args, s, vec![event]).await?;
        }
        AcpFact::PermissionExpired { .. } | AcpFact::ElicitationClosed { .. } => {
            expire(ctx, args, s, vec![fact]).await?
        }
        AcpFact::PromptEnded {
            stop_reason,
            cancelled,
        } => {
            s.start_note = None;
            let outcome = if cancelled {
                Terminal::Cancelled
            } else {
                Terminal::Completed(stop_reason)
            };
            steering::finish_prompt(ctx, args, s, outcome).await?;
        }
        AcpFact::SteeringAccepted { request_id } => {
            steering::resolve(ctx, args, s, request_id, None).await?;
        }
        AcpFact::SteeringRejected { request_id, reason } => {
            steering::resolve(ctx, args, s, request_id, Some(reason)).await?;
        }
        AcpFact::RequestFailed {
            method,
            code,
            message,
        } => {
            let reason = format!("{method}: {message} ({code})");
            match method {
                AcpMethod::SetConfigOption => {
                    config::reject(ctx, args, s, api::AgentApiError::rejected(reason), true)
                        .await?;
                }
                AcpMethod::Prompt if s.log.active.is_some() => {
                    let reason = s.explained(reason);
                    steering::finish_prompt(ctx, args, s, Terminal::Failed(reason)).await?;
                }
                // Whatever the reason, a conversation that does not load is
                // never silently replaced by a fresh one. An agent that went
                // without its login may load it once it has that again.
                AcpMethod::LoadSession if s.start_note.is_none() => {
                    return Err(conversation_lost_error(reason));
                }
                _ => return Err(generation_error(reason)),
            }
        }
        AcpFact::Interrupted { .. } => {
            return Err(generation_error("external agent interrupted"));
        }
        AcpFact::Update { .. } => {}
    }
    Ok(())
}

pub(super) async fn expire(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    facts: Vec<AcpFact>,
) -> anyhow::Result<()> {
    let events = expire_events(s, facts);
    append(ctx, args, s, events).await
}
/// A blocking interaction expires when the agent releases its request.
fn expire_events(s: &mut Snapshot, facts: Vec<AcpFact>) -> Vec<ExternalEvent> {
    let mut events = Vec::new();
    for fact in facts {
        let held = |pending: &PendingInteraction| match (&fact, pending) {
            (AcpFact::PermissionExpired { request_id }, PendingInteraction::Permission(p)) => {
                p.request_id == *request_id
            }
            (
                AcpFact::ElicitationClosed { request_id },
                PendingInteraction::Form {
                    request_id: held, ..
                },
            ) => held == request_id,
            _ => false,
        };
        let Some(id) = s
            .interactions
            .iter()
            .find_map(|(id, pending)| held(pending).then(|| id.clone()))
        else {
            continue;
        };
        s.interactions.remove(&id);
        if let Some(open) = s
            .log
            .pending_interactions
            .get(&id)
            .filter(|open| open.blocking)
        {
            events.push(ExternalEvent::InteractionExpired {
                run_id: open.run_id,
                interaction_id: id,
            });
        }
    }
    events
}

fn next_interaction_id(s: &Snapshot) -> anyhow::Result<String> {
    let number = s
        .log
        .interactions
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("external interaction IDs exhausted"))?;
    Ok(format!("interaction_{number}"))
}

/// The option Codex adds to a choice whose own answer goes to its note field.
const OTHER_OPTION: &str = "None of the above";

/// A form's fields as interaction fields. Agent forms offer only their own
/// options, except that a choice with an own-answer box (Codex's note,
/// Claude's "Other") becomes one choice that accepts an own answer; the box
/// and Codex's "None of the above" option fold into it.
fn form_fields(
    fields: Vec<acp::AcpFormField>,
) -> (Vec<harness::InteractionField>, BTreeMap<String, FormNote>) {
    let choice = |id: &str| {
        fields
            .iter()
            .any(|field| field.id == id && matches!(field.kind, acp::AcpFieldKind::Choice { .. }))
    };
    let mut notes = BTreeMap::new();
    for field in &fields {
        if let Some(question) = &field.note_for
            && matches!(field.kind, acp::AcpFieldKind::Text { .. })
            && choice(question)
            && !notes.contains_key(question)
        {
            notes.insert(
                question.clone(),
                FormNote {
                    field: field.id.clone(),
                    other_option: None,
                },
            );
        }
    }
    let folded = notes
        .values()
        .map(|note| note.field.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let fields = fields
        .into_iter()
        .filter(|field| !folded.contains(&field.id))
        .map(|field| {
            let mut note = notes.get_mut(&field.id);
            harness::InteractionField {
                input: match field.kind {
                    acp::AcpFieldKind::Text { max_length, .. } => {
                        harness::InteractionFieldInput::Text { max_length }
                    }
                    acp::AcpFieldKind::Number {
                        integer,
                        minimum,
                        maximum,
                    } => harness::InteractionFieldInput::Number {
                        integer,
                        minimum,
                        maximum,
                    },
                    acp::AcpFieldKind::Boolean => harness::InteractionFieldInput::Boolean,
                    acp::AcpFieldKind::Choice { options, multiple } => {
                        let allow_other = note.is_some();
                        let mut kept = Vec::with_capacity(options.len());
                        for option in options {
                            match note {
                                Some(ref mut note) if option.value == OTHER_OPTION => {
                                    note.other_option = Some(option.value);
                                }
                                _ => kept.push(harness::InteractionChoice {
                                    value: option.value,
                                    label: option.label,
                                }),
                            }
                        }
                        harness::InteractionFieldInput::Choice {
                            options: kept,
                            multiple,
                            allow_other,
                        }
                    }
                },
                id: field.id,
                title: field.title,
                description: field.description,
                required: field.required,
            }
        })
        .collect();
    (fields, notes)
}

/// Response values in the agent's form shape: an own answer to a folded choice
/// goes to its note field, with the choice set to the agent's "different
/// answer" option when it has one.
pub(super) fn form_content(
    fields: &[harness::InteractionField],
    notes: &BTreeMap<String, FormNote>,
    values: &harness::InteractionValues,
) -> anyhow::Result<BTreeMap<String, serde_json::Value>> {
    let mut content = BTreeMap::new();
    for (key, value) in values {
        let offered = |text: &str| {
            fields.iter().any(|field| {
                field.id == *key
                    && matches!(&field.input, harness::InteractionFieldInput::Choice { options, .. }
                        if options.iter().any(|option| option.value == text))
            })
        };
        let Some(note) = notes.get(key) else {
            content.insert(key.clone(), serde_json::to_value(value)?);
            continue;
        };
        match value {
            harness::InteractionValue::Text(text) if !offered(text) => {
                if let Some(other) = &note.other_option {
                    content.insert(key.clone(), serde_json::Value::String(other.clone()));
                }
                content.insert(note.field.clone(), serde_json::Value::String(text.clone()));
            }
            // Several choices: the offered ones stay picks, own answers go to the box.
            harness::InteractionValue::List(choices) => {
                let (picked, own): (Vec<&String>, Vec<&String>) =
                    choices.iter().partition(|choice| offered(choice));
                if !picked.is_empty() {
                    content.insert(key.clone(), serde_json::to_value(picked)?);
                }
                if !own.is_empty() {
                    let own = own.iter().map(|text| text.as_str()).collect::<Vec<_>>();
                    content.insert(
                        note.field.clone(),
                        serde_json::Value::String(own.join(", ")),
                    );
                }
            }
            _ => {
                content.insert(key.clone(), serde_json::to_value(value)?);
            }
        }
    }
    Ok(content)
}

pub(super) async fn cancel_and_stop(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    config::failed(ctx, s, "external run cancelled");
    steering::interrupt(s);
    let transition = s.driver.interrupt();
    expire(ctx, args, s, transition.facts).await?;
    // The run was cancelled whether or not the environment answers the stop.
    retire(ctx, args, s).await?;
    record_unrestorable_loss(ctx, args, s, ENDED_REASON).await?;
    if let Some(run) = s.active_run() {
        let outcome = steering::terminal_or(s, Terminal::Cancelled);
        finish(ctx, args, s, run, outcome).await?;
    }
    Ok(())
}

/// Stop the recorded process by its id, without the log. Used when the log
/// itself refuses appends.
pub(super) async fn stop_process(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &Snapshot,
) -> anyhow::Result<()> {
    let instance = s
        .log
        .instance
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no recorded agent instance"))?;
    transport_to(ctx, args, &instance.id, Operation::Stop)
        .await
        .map(drop)
}

/// Stop the recorded process, import what it wrote while stopping, and record
/// it stopped. Fails with a [`GenerationError`] if the environment does not
/// answer within its budgets.
pub(super) async fn stop(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    let Some(instance_id) = s.log.instance.as_ref().map(|i| i.id.clone()) else {
        return Ok(());
    };
    transport_to(ctx, args, &instance_id, Operation::Stop).await?;
    drain(ctx, args, s, &instance_id).await?;
    append(
        ctx,
        args,
        s,
        vec![ExternalEvent::InstanceStopped { instance_id }],
    )
    .await?;
    forget_process(s);
    Ok(())
}

/// Drop the protocol state of a process the controller no longer drives,
/// keeping its last configuration menu for readers.
fn forget_process(s: &mut Snapshot) {
    s.config.retire(&s.driver);
    s.driver = AcpDriver::default();
    s.interactions.clear();
    s.cursor = 0;
    s.restoring = false;
    s.start_note = None;
}

/// [`stop`], tolerating an environment that does not answer: the process is
/// then recorded lost and keeps its id, so a later start or cleanup can still
/// stop it.
pub(super) async fn retire(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    match stop(ctx, args, s).await {
        Err(error) if error.is::<GenerationError>() => {
            s.warning = Some(error.to_string());
            abandon(ctx, args, s, error.to_string()).await
        }
        result => result,
    }
}

/// Give up on the live process. It stays recorded until it is confirmed stopped.
async fn abandon(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    reason: String,
) -> anyhow::Result<()> {
    if let Some(instance_id) = s.log.live_instance().map(str::to_owned) {
        append(
            ctx,
            args,
            s,
            vec![ExternalEvent::InstanceLost {
                instance_id,
                reason,
            }],
        )
        .await?;
    }
    forget_process(s);
    Ok(())
}

/// Retire an idle process. One whose agent cannot load its conversation
/// takes the conversation with it.
pub(super) async fn retire_idle(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    s.idle_since = None;
    stop(ctx, args, s).await?;
    record_unrestorable_loss(ctx, args, s, IDLE_STOP_REASON).await?;
    Ok(())
}

pub(super) async fn lost(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    reason: String,
) -> anyhow::Result<()> {
    let (events, run) = fence(s, &reason);
    append(ctx, args, s, events).await?;
    // Drain before finishing so output the instance wrote before it was
    // lost still belongs to the fenced run.
    match stop(ctx, args, s).await {
        Err(error) if error.is::<GenerationError>() => {
            s.warning = Some(error.to_string());
            forget_process(s);
        }
        result => result?,
    }
    let lost = record_unrestorable_loss(ctx, args, s, ENDED_REASON).await?;
    if let Some((run, outcome)) = run {
        finish(ctx, args, s, run, outcome.or_lost(lost)).await?;
    }
    Ok(())
}

/// The recorded conversation cannot be loaded. The active run fails with the
/// reason, the process is retired, and the loss is recorded once.
pub(super) async fn conversation_lost(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    reason: String,
) -> anyhow::Result<()> {
    config::failed_with(ctx, s, conversation_lost_api_error(&reason));
    steering::interrupt(s);
    let transition = s.driver.interrupt();
    expire(ctx, args, s, transition.facts).await?;
    if s.log.live_instance().is_some() {
        retire(ctx, args, s).await?;
    }
    if s.log.conversation_lost.is_none() {
        append(
            ctx,
            args,
            s,
            vec![ExternalEvent::ConversationLost {
                reason: reason.clone(),
            }],
        )
        .await?;
    }
    if let Some(run) = s.active_run() {
        finish(ctx, args, s, run, Terminal::ConversationLost(reason)).await?;
    }
    Ok(())
}

// A generation with an uncertain write may have executed the prompt.
// Remove that run permanently and retain only its terminal observation.
fn fence(s: &mut Snapshot, reason: &str) -> (Vec<ExternalEvent>, Option<(u64, Terminal)>) {
    steering::interrupt(s);
    let transition = s.driver.interrupt();
    let mut events = expire_events(s, transition.facts);
    if let Some(instance_id) = s.log.live_instance() {
        events.push(ExternalEvent::InstanceLost {
            instance_id: instance_id.to_owned(),
            reason: reason.to_owned(),
        });
    }
    let run = s.active_run().map(|run| {
        let outcome = if s.progress.prompted {
            Terminal::Interrupted(reason.to_owned())
        } else {
            Terminal::Failed(reason.to_owned())
        };
        (run, steering::terminal_or(s, outcome))
    });
    (events, run)
}

// Stop takes effect asynchronously at envd. Keep importing until the
// terminal tree and its journal end have both settled, within a budget.
async fn drain(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    instance_id: &str,
) -> anyhow::Result<()> {
    let started = now(ctx);
    // A process never prompted for the active run, such as an idle one given
    // up on as the run began, wrote nothing that belongs to it.
    let run_id = s.active_run().filter(|_| s.progress.prompted);
    loop {
        let request = pump_request(
            ctx,
            args,
            s,
            instance_id,
            run_id,
            false,
            millis(timing::DRAIN_WAIT),
        );
        let result = ctx
            .execute_activity(
                WorkflowActivities::external_session_pump,
                request,
                crate::external_pump_activity_options(timing::DRAIN_WAIT),
            )
            .await
            .map_err(|e| pump_failure(&e))?;
        imported(ctx, args, s, instance_id, run_id, &result).await?;
        if result.stop.settled {
            return Ok(());
        }
        if now(ctx).saturating_sub(started) >= millis(timing::DRAIN_BUDGET) {
            return Err(generation_error(
                "the stopping agent process did not settle in time",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::{
        SessionPosition,
        external::{ExternalInstanceRecord, ExternalRunRecord},
    };
    use serde_json::json;

    fn receive(driver: &mut AcpDriver, frame: serde_json::Value) -> acp::AcpTransition {
        driver
            .receive(&serde_json::to_vec(&frame).unwrap())
            .unwrap()
    }

    fn outstanding() -> Snapshot {
        let mut driver = AcpDriver::default();
        let init = driver.initialize().unwrap();
        receive(
            &mut driver,
            json!({
                "jsonrpc": "2.0",
                "id": init.frame["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": {"loadSession": true}
                }
            }),
        );
        let open = driver.open("/work", None).unwrap();
        receive(
            &mut driver,
            json!({
                "jsonrpc": "2.0",
                "id": open.frame["id"],
                "result": {"sessionId": "s"}
            }),
        );
        driver.prompt().unwrap();
        let transition = receive(
            &mut driver,
            json!({
                "jsonrpc": "2.0",
                "id": "callback",
                "method": "session/request_permission",
                "params": {
                    "sessionId": "s",
                    "toolCall": {"toolCallId": "edit", "title": "Edit file"},
                    "options": [{"kind": "allow_once", "optionId": "go", "name": "Allow once"}]
                }
            }),
        );
        let AcpFact::PermissionRequested(permission) = transition.facts.into_iter().next().unwrap()
        else {
            panic!("missing callback")
        };
        let mut s = Snapshot {
            interactions: BTreeMap::from([(
                "interaction_2".into(),
                PendingInteraction::Permission(permission.into()),
            )]),
            driver,
            progress: RunProgress {
                prompted: true,
                cancel_at: None,
            },
            ..Default::default()
        };
        s.log.head = Some(SessionPosition {
            seq: harness::EventSeq::new(9),
        });
        s.log.instance = Some(ExternalInstanceRecord {
            id: "generation-1".into(),
            lost: None,
            bound: true,
        });
        s.log.conversation = Some("s".into());
        s.log.can_restore = true;
        s.log.pending_interactions.insert(
            "interaction_2".into(),
            harness::external::ExternalPendingInteraction {
                run_id: 7,
                blocking: true,
                fields: Vec::new(),
            },
        );
        s.log.active = Some(ExternalRunRecord {
            id: 7,
            submission_id: None,
            source: RunSource::Input { input: vec![] },
            requested_by: None,
            notify: vec![],
            cancellation_requested: false,
        });
        s
    }

    #[test]
    fn uncertain_prompt_fences_the_generation_and_never_requeues_the_run() {
        let mut s = outstanding();
        let (events, terminal) = fence(&mut s, "send outcome unknown");
        assert_eq!(
            events,
            [
                ExternalEvent::InteractionExpired {
                    run_id: 7,
                    interaction_id: "interaction_2".into()
                },
                ExternalEvent::InstanceLost {
                    instance_id: "generation-1".into(),
                    reason: "send outcome unknown".into()
                }
            ]
        );
        let (run, outcome) = terminal.unwrap();
        assert!(matches!(
            outcome.clone().event(run).0,
            ExternalEvent::RunInterrupted { run_id: 7, .. }
        ));
        assert!(s.interactions.is_empty());
        assert!(s.driver.prompt().is_err());
        // Appending the fence and the terminal moves the fold; the run is not requeued.
        for (seq, event) in events.iter().chain([&outcome.event(run).0]).enumerate() {
            s.log.apply(
                &SessionPosition {
                    seq: harness::EventSeq::new(10 + seq as u64),
                },
                event,
            );
        }
        assert!(s.log.active.is_none() && s.log.queued.is_empty());
        assert!(s.log.live_instance().is_none());
        assert_eq!(s.log.instance.as_ref().unwrap().id, "generation-1");
        let mut rolled: Snapshot =
            serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert!(fence(&mut rolled, "retry").1.is_none());
        assert_eq!(rolled.log.conversation.as_deref(), Some("s"));
    }

    #[test]
    fn starts_recorded_without_a_report_still_replay() {
        use temporalio_common::data_converters::{
            GenericPayloadConverter as _, PayloadConverter, SerializationContext,
            SerializationContextData,
        };
        let converter = PayloadConverter::default();
        let data = SerializationContextData::None;
        let context = SerializationContext::new(&data, &converter);
        // The activity used to return nothing.
        let recorded = converter.to_payload(&context, &()).unwrap();
        let report: Option<crate::ExternalStartReport> =
            converter.from_payload(&context, recorded).unwrap();
        assert_eq!(report, None);
    }

    #[test]
    fn a_failure_names_what_the_agent_was_started_without() {
        let mut s = outstanding();
        assert_eq!(s.explained("it ended".into()), "it ended");
        let stored = serde_json::to_value(&s).unwrap();
        assert!(stored.get("start_note").is_none());
        let report = crate::ExternalStartReport::new([
            ("CLAUDE_TOKEN", "credential claude has expired"),
            ("KEY", "credential key was revoked"),
        ]);
        s.start_note = report.note();
        assert_eq!(
            s.explained("it ended".into()),
            "it ended (the agent was started without CLAUDE_TOKEN: credential claude has \
             expired; KEY: credential key was revoked)"
        );
        // Another process may get them.
        forget_process(&mut s);
        assert_eq!(s.explained("it ended".into()), "it ended");
        assert_eq!(crate::ExternalStartReport::new([]).note(), None);
    }

    #[test]
    fn a_restarted_controller_treats_an_unbound_process_as_replaying() {
        let mut s = outstanding();
        // The recorded process bound the conversation: its output is new.
        s.log.instance.as_mut().unwrap().bound = true;
        assert!(!restoring_on_recovery(&s.log));
        // A successor still loading the recorded conversation replays it.
        s.log.instance.as_mut().unwrap().bound = false;
        assert!(restoring_on_recovery(&s.log));
        // A process opening a fresh conversation replays nothing.
        s.log.conversation = None;
        assert!(!restoring_on_recovery(&s.log));
    }

    #[test]
    fn a_conversation_goes_with_a_process_that_cannot_load_it_again() {
        let mut s = outstanding();
        s.log.can_restore = false;
        // While the process is driven, the conversation lives in it.
        assert!(!loses_conversation(&s.log));
        let (events, _) = fence(&mut s, "environment unreachable");
        for (seq, event) in events.iter().enumerate() {
            s.log.apply(
                &SessionPosition {
                    seq: harness::EventSeq::new(10 + seq as u64),
                },
                event,
            );
        }
        assert!(loses_conversation(&s.log));
        // A restorable agent loads it in its next process.
        s.log.can_restore = true;
        assert!(!loses_conversation(&s.log));
        s.log.can_restore = false;
        // Recorded once.
        s.log.conversation_lost = Some(ENDED_REASON.into());
        assert!(!loses_conversation(&s.log));
        // Nothing to lose before the agent bound a conversation.
        s.log.conversation_lost = None;
        s.log.conversation = None;
        assert!(!loses_conversation(&s.log));
    }

    #[test]
    fn an_unprompted_run_fails_rather_than_reporting_an_interrupted_turn() {
        let mut s = outstanding();
        s.progress.prompted = false;
        let (_, terminal) = fence(&mut s, "launch failed");
        let (run, outcome) = terminal.unwrap();
        assert!(matches!(
            outcome.event(run).0,
            ExternalEvent::RunFailed {
                run_id: 7,
                failure: harness::external::ExternalRunFailure::Agent,
                ..
            }
        ));
    }

    #[test]
    fn cancelling_expires_the_scoped_permission_and_answers_the_callback() {
        let mut s = outstanding();
        let transition = s.driver.cancel().unwrap();
        let events = expire_events(&mut s, transition.facts);
        assert_eq!(
            events,
            [ExternalEvent::InteractionExpired {
                run_id: 7,
                interaction_id: "interaction_2".into(),
            }]
        );
        assert!(s.interactions.is_empty());
        assert_eq!(transition.commands.len(), 2);
        assert_eq!(transition.commands[0].frame["method"], "session/cancel");
        assert_eq!(transition.commands[1].frame["id"], "callback");
        assert_eq!(
            transition.commands[1].frame["result"]["outcome"]["outcome"],
            "cancelled"
        );
        assert!(s.driver.cancel().unwrap().commands.is_empty());
    }

    /// The outstanding run's agent asks with a form, async or holding the turn.
    fn with_form(detached: bool) -> (Snapshot, acp::AcpElicitation) {
        let mut s = outstanding();
        let mut meta = json!({});
        if detached {
            meta = json!({"codex": {"delivery": "async"}});
        }
        let transition = receive(
            &mut s.driver,
            json!({
                "jsonrpc": "2.0",
                "id": "form",
                "method": "elicitation/create",
                "params": {
                    "sessionId": "s",
                    "mode": "form",
                    "message": "Which pattern?",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "pattern": {"type": "string", "oneOf": [
                                {"const": "glider", "title": "Glider"},
                                {"const": "blinker", "title": "Blinker"}
                            ]}
                        }
                    },
                    "_meta": meta
                }
            }),
        );
        let Some(AcpFact::ElicitationRequested(form)) = transition.facts.into_iter().next() else {
            panic!("missing form")
        };
        assert_eq!(form.detached, detached);
        let (fields, notes) = form_fields(form.fields.clone());
        if !detached {
            s.interactions.insert(
                "interaction_3".into(),
                PendingInteraction::Form {
                    request_id: form.request_id.clone(),
                    fields: fields.clone(),
                    notes,
                },
            );
        }
        s.log.pending_interactions.insert(
            "interaction_3".into(),
            harness::external::ExternalPendingInteraction {
                run_id: 7,
                blocking: !detached,
                fields: if detached { fields } else { Vec::new() },
            },
        );
        (s, form)
    }

    #[test]
    fn form_fields_keep_their_choices_and_offer_nothing_else() {
        let (_, form) = with_form(true);
        let (fields, notes) = form_fields(form.fields);
        assert!(notes.is_empty());
        assert_eq!(fields.len(), 1);
        let harness::InteractionFieldInput::Choice {
            options,
            multiple,
            allow_other,
        } = &fields[0].input
        else {
            panic!("expected a choice, got {:?}", fields[0].input)
        };
        assert_eq!(
            options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(),
            ["glider", "blinker"]
        );
        assert!(!multiple && !allow_other);
        harness::validate_interaction_fields(&fields).expect("presentable");
    }

    #[test]
    fn a_closed_async_form_stays_open_and_a_closed_blocking_form_expires() {
        let (mut async_form, form) = with_form(true);
        let closed = vec![AcpFact::ElicitationClosed {
            request_id: form.request_id.clone(),
        }];
        assert!(expire_events(&mut async_form, closed.clone()).is_empty());
        assert!(
            async_form
                .log
                .pending_interactions
                .contains_key("interaction_3")
        );

        let (mut blocking, _) = with_form(false);
        assert_eq!(
            expire_events(&mut blocking, closed),
            [ExternalEvent::InteractionExpired {
                run_id: 7,
                interaction_id: "interaction_3".into(),
            }]
        );
        assert!(!blocking.interactions.contains_key("interaction_3"));
    }

    #[test]
    fn a_new_process_releases_requests_but_keeps_open_forms() {
        let (mut s, _) = with_form(true);
        forget_process(&mut s);
        assert!(s.interactions.is_empty());
        assert_eq!(
            s.log.pending_interactions["interaction_3"].fields[0].id,
            "pattern"
        );
    }

    #[test]
    fn a_choice_with_a_note_field_becomes_one_choice_with_an_own_answer() {
        let choice = |value: &str| acp::AcpChoice {
            value: value.into(),
            label: Some(value.into()),
        };
        let field = |id: &str, kind, note_for: Option<&str>| acp::AcpFormField {
            id: id.into(),
            title: Some(id.into()),
            description: None,
            required: false,
            kind,
            note_for: note_for.map(str::to_owned),
        };
        let text = acp::AcpFieldKind::Text {
            min_length: None,
            max_length: None,
        };
        let (fields, notes) = form_fields(vec![
            field(
                "question_0",
                acp::AcpFieldKind::Choice {
                    options: vec![choice("Kiwi"), choice("Mango"), choice(OTHER_OPTION)],
                    multiple: false,
                },
                None,
            ),
            field("question_0_note", text.clone(), Some("question_0")),
            field("question_1", text, None),
        ]);
        assert_eq!(
            fields.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            ["question_0", "question_1"]
        );
        let harness::InteractionFieldInput::Choice {
            options,
            allow_other,
            ..
        } = &fields[0].input
        else {
            panic!("expected a choice")
        };
        assert!(*allow_other);
        assert_eq!(
            options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(),
            ["Kiwi", "Mango"]
        );

        let text = |value: &str| harness::InteractionValue::Text(value.into());
        let chosen = form_content(
            &fields,
            &notes,
            &harness::InteractionValues::from([("question_0".into(), text("Kiwi"))]),
        )
        .unwrap();
        assert_eq!(
            chosen,
            BTreeMap::from([("question_0".into(), json!("Kiwi"))])
        );
        let own = form_content(
            &fields,
            &notes,
            &harness::InteractionValues::from([
                ("question_0".into(), text("Durian")),
                ("question_1".into(), text("no")),
            ]),
        )
        .unwrap();
        assert_eq!(
            own,
            BTreeMap::from([
                ("question_0".into(), json!(OTHER_OPTION)),
                ("question_0_note".into(), json!("Durian")),
                ("question_1".into(), json!("no")),
            ])
        );
    }

    #[test]
    fn a_multiple_choice_sends_its_own_answers_through_the_other_box() {
        let field = |id: &str, kind, note_for: Option<&str>| acp::AcpFormField {
            id: id.into(),
            title: Some(id.into()),
            description: None,
            required: false,
            kind,
            note_for: note_for.map(str::to_owned),
        };
        let (fields, notes) = form_fields(vec![
            field(
                "question_0",
                acp::AcpFieldKind::Choice {
                    options: vec![acp::AcpChoice {
                        value: "Glider".into(),
                        label: None,
                    }],
                    multiple: true,
                },
                None,
            ),
            field(
                "question_0_custom",
                acp::AcpFieldKind::Text {
                    min_length: None,
                    max_length: None,
                },
                Some("question_0"),
            ),
        ]);
        assert_eq!(fields.len(), 1);
        assert!(matches!(
            fields[0].input,
            harness::InteractionFieldInput::Choice {
                multiple: true,
                allow_other: true,
                ..
            }
        ));
        let content = form_content(
            &fields,
            &notes,
            &harness::InteractionValues::from([(
                "question_0".into(),
                harness::InteractionValue::List(vec![
                    "Glider".into(),
                    "Acorn".into(),
                    "Toad".into(),
                ]),
            )]),
        )
        .unwrap();
        assert_eq!(
            content,
            BTreeMap::from([
                ("question_0".into(), json!(["Glider"])),
                ("question_0_custom".into(), json!("Acorn, Toad")),
            ])
        );
    }
}
