use super::*;
use crate::{
    ExternalImportRequest, ExternalTransportOperation as Operation, ExternalTransportRequest,
};
use harness::external::{
    ExternalInteractionOption,
    acp::{AcpCommand, AcpFact},
};
use sha2::{Digest, Sha256};
use std::fmt::{Display, Formatter};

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

async fn transport(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &Snapshot,
    operation: Operation,
) -> anyhow::Result<()> {
    let retry = if matches!(operation, Operation::Stop | Operation::Ack { .. }) {
        crate::activity_options()
    } else {
        crate::recovery_poll_activity_options()
    };
    let request = ExternalTransportRequest {
        environment_id: args.environment_id.clone(),
        instance_id: s
            .instance
            .clone()
            .ok_or_else(|| anyhow::anyhow!("missing live agent instance"))?,
        operation,
    };
    ctx.execute_activity(
        WorkflowActivities::external_session_transport,
        request,
        retry,
    )
    .await
    .map_err(|e| generation_error(super::super::session::activity_failure_message(&e)))
}

pub(super) async fn begin(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    if s.instance.is_some() {
        return config::ready(ctx, args, s).await;
    }
    if s.conversation.is_some() && !s.can_restore {
        return Err(generation_error(
            "external agent cannot restore the lost conversation",
        ));
    }
    s.generation = s
        .generation
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("agent generations exhausted"))?;
    let digest = hex::encode(Sha256::digest(ctx.workflow_id().as_bytes()));
    let instance_id = format!("ls-{digest}-{}", s.generation);
    s.instance = Some(instance_id.clone());
    s.cursor = 0;
    s.restoring = false;
    s.driver = AcpDriver::default();
    transport(
        ctx,
        args,
        s,
        Operation::Start {
            agent_id: args.agent_id.clone(),
            cwd: s.cwd.clone(),
        },
    )
    .await?;
    append(
        ctx,
        args,
        s,
        vec![ExternalEvent::InstanceStarted { instance_id }],
    )
    .await?;
    let command = if ctx.patched("external-session-config-options") {
        s.driver.initialize_with_config_options()
    } else {
        s.driver.initialize()
    }
    .map_err(generation_error)?;
    send(ctx, args, s, command, None, None).await
}

pub(super) async fn send(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    command: AcpCommand,
    prompt: Option<RunSource>,
    agent_messages: Option<harness::external::ExternalAgentMessageDispatch>,
) -> anyhow::Result<()> {
    let through = agent_messages.as_ref().map(|notes| notes.through);
    append(
        ctx,
        args,
        s,
        vec![ExternalEvent::CommandDispatched {
            run_id: s.active.as_ref().map(|r| r.id),
            operation_id: command.operation_id.clone(),
            agent_messages,
            instance_id: s
                .instance
                .clone()
                .ok_or_else(|| anyhow::anyhow!("command has no external generation"))?,
        }],
    )
    .await?;
    // A pipe failure can leave execution uncertain. A later run must not blindly replay
    // notes from an attempted prompt into the same restored harness conversation.
    if let Some(through) = through {
        s.dispatched_agent_message = through;
    }
    transport(ctx, args, s, Operation::Send { command, prompt }).await
}

pub(super) async fn prompt(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    let run = s
        .active
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("external prompt without an active run"))?;
    let mut source = run.source.clone();
    let command = s.driver.prompt("").map_err(generation_error)?;
    let mut dispatch = None;
    if s.last_agent_message > s.dispatched_agent_message {
        let request = crate::ExternalPromptNotesRequest {
            session_id: args.session_id.clone(),
            environment_id: args.environment_id.clone(),
            after: s.dispatched_agent_message,
            through: s.last_agent_message,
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
        let RunSource::Input { input } = &mut source;
        let mut entries = prepared.entries;
        entries.append(input);
        *input = entries;
        if let Some(warning) = prepared.dispatch.warning() {
            s.warning = Some(warning);
        }
        dispatch = Some(prepared.dispatch);
    }
    s.active
        .as_mut()
        .expect("active run checked above")
        .prompted = true;
    send(ctx, args, s, command, Some(source), dispatch).await
}

pub(super) enum CommitBoundary {
    Open,
    SteeringAccepted,
    Finalized,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn commit(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    instance_id: &str,
    run_id: Option<u64>,
    from: u64,
    through: u64,
    replay: bool,
    boundary: CommitBoundary,
    visible_through: Option<u64>,
) -> anyhow::Result<Option<harness::BlobRef>> {
    let request = crate::ExternalCommitRequest {
        session_id: args.session_id.clone(),
        environment_id: args.environment_id.clone(),
        instance_id: instance_id.into(),
        run_id,
        from,
        through,
        replay,
        finalized: matches!(boundary, CommitBoundary::Finalized),
        steering_accepted: matches!(boundary, CommitBoundary::SteeringAccepted),
        visible_through,
        expected_head: s.head.clone(),
        observed_at_ms: now(ctx),
    };
    let result = ctx
        .execute_activity(
            WorkflowActivities::external_session_commit,
            request,
            crate::activity_options(),
        )
        .await
        .map_err(|e| anyhow::anyhow!(super::super::session::activity_failure_message(&e)))?;
    s.head = result.head;
    Ok(result.output)
}

async fn commit_prefix(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    instance: &str,
    run_id: Option<u64>,
    result: &crate::ExternalImportResult,
) -> anyhow::Result<()> {
    if let Some(replay) = result.semantic_replay {
        // Imports stop at the first control frame, even if more frames arrived
        // on the same journal page. Seal preceding text before appending the
        // steering event. The next import owns any subsequent assistant text.
        let boundary = if result
            .facts
            .iter()
            .any(|fact| matches!(fact, AcpFact::SteeringAccepted { .. }))
        {
            CommitBoundary::SteeringAccepted
        } else {
            CommitBoundary::Open
        };
        commit(
            ctx,
            args,
            s,
            instance,
            run_id,
            s.cursor,
            result.cursor,
            replay,
            boundary,
            result.visible_through,
        )
        .await?;
        if let Some(run_id) = run_id {
            s.semantic = Some(SemanticRun {
                run_id,
                instance_id: instance.to_owned(),
                cursor: result.cursor,
            });
        }
    }
    Ok(())
}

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
    if s.active
        .as_ref()
        .and_then(|r| r.cancel_at)
        .is_some_and(|started| now(ctx).saturating_sub(started) >= 10_000)
    {
        return cancel_and_stop(ctx, args, s).await;
    }
    let instance_id = s
        .instance
        .clone()
        .ok_or_else(|| anyhow::anyhow!("external run missing its generation"))?;
    let wait_ms = s
        .active
        .as_ref()
        .and_then(|r| r.cancel_at)
        .map_or(20_000, |started| {
            10_000u64.saturating_sub(now(ctx).saturating_sub(started))
        });
    let mut checkpoint = s.driver.clone();
    // Descriptors enter history on observations only. Polls on a quiet run
    // and streamed text batches carry only ACP correlation state.
    checkpoint.clear_config_checkpoint();
    let poll_budget = config_budget.into_iter().chain(steer_budget).min();
    let request = ExternalImportRequest {
        wait_ms: poll_budget.map_or(wait_ms, |budget| wait_ms.min(budget)),
        drain_replay: None,
        environment_id: args.environment_id.clone(),
        instance_id: instance_id.clone(),
        cursor: s.cursor,
        driver: checkpoint,
        run_id: s.active.as_ref().map(|r| r.id),
    };
    let mut options = crate::activity_options();
    if let Some(budget) = poll_budget {
        // A disconnected envd can otherwise keep a read retrying past the
        // deadline without ever giving the controller a chance to check it.
        options.close_timeouts = temporalio_sdk::ActivityCloseTimeouts::ScheduleToClose(
            std::time::Duration::from_millis(budget),
        );
    }
    let activity = ctx.execute_activity(
        WorkflowActivities::external_session_import,
        request,
        options,
    );
    let pending = ctx.wait_for_state(|w| {
        !w.inbox.is_empty() || (!w.state.config.pending() && !w.config_requests.is_empty())
    });
    let cancelled = ctx.cancelled().fuse();
    pin_mut!(activity, pending, cancelled);
    // The read acknowledges only the previous committed cursor. A preempted
    // read leaves this new prefix available when the admission completes.
    let result=select_biased!{
        result=activity.as_mut().fuse()=>result,
        _=pending=>{temporalio_sdk::CancellableFuture::cancel(activity.as_ref().get_ref());return Ok(());},
        _=cancelled=>{temporalio_sdk::CancellableFuture::cancel(activity.as_ref().get_ref());return Ok(());},
    }.map_err(|e|generation_error(super::super::session::activity_failure_message(&e)))?;
    let run_id = s.active.as_ref().map(|r| r.id);
    commit_prefix(ctx, args, s, &instance_id, run_id, &result).await?;
    append(ctx, args, s, result.events).await?;
    s.cursor = result.cursor;
    let mut driver = result.driver;
    driver.inherit_config_options(&mut s.driver);
    s.driver = driver;
    for fact in result.facts {
        match fact {
            AcpFact::Initialized { load_session, .. } => {
                s.can_restore = load_session;
                let supports_steering = s.driver.supports_steering();
                append(
                    ctx,
                    args,
                    s,
                    vec![ExternalEvent::CapabilitiesNegotiated {
                        instance_id: instance_id.clone(),
                        load_session,
                        supports_steering,
                    }],
                )
                .await?;
                s.restoring = s.conversation.is_some();
                let command = s
                    .driver
                    .open(&s.cwd, s.conversation.as_deref())
                    .map_err(generation_error)?;
                send(ctx, args, s, command, None, None).await?;
            }
            AcpFact::Authenticated => {
                s.restoring = s.conversation.is_some();
                let command = s
                    .driver
                    .open(&s.cwd, s.conversation.as_deref())
                    .map_err(generation_error)?;
                send(ctx, args, s, command, None, None).await?;
            }
            AcpFact::ConversationBound {
                session_id,
                restored,
            } => {
                s.restoring = false;
                s.conversation = Some(session_id.clone());
                append(
                    ctx,
                    args,
                    s,
                    vec![ExternalEvent::ConversationBound {
                        instance_id: instance_id.clone(),
                        conversation_id: session_id,
                        restored,
                    }],
                )
                .await?;
                config::ready(ctx, args, s).await?;
            }
            AcpFact::ConfigOptionSet => config::ready(ctx, args, s).await?,
            AcpFact::PermissionRequested(permission) => {
                let run = s.active.as_ref().ok_or_else(|| {
                    generation_error("unexpected permission without an active run")
                })?;
                s.next_permission = s
                    .next_permission
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("external approval IDs exhausted"))?;
                let id = format!("approval_{}", s.next_permission);
                let event = ExternalEvent::InteractionRequested {
                    run_id: run.id,
                    interaction_id: id.clone(),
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
                };
                s.permissions.insert(id, permission.into());
                append(ctx, args, s, vec![event]).await?;
            }
            AcpFact::PermissionExpired { .. } => expire(ctx, args, s, vec![fact]).await?,
            AcpFact::PromptEnded { stop_reason } => {
                let outcome = if stop_reason == "cancelled" {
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
                if method == "session/set_config_option" {
                    config::reject(ctx, args, s, api::AgentApiError::rejected(reason), true)
                        .await?;
                } else if method == "session/prompt" && s.active.is_some() {
                    steering::finish_prompt(ctx, args, s, Terminal::Failed(reason)).await?;
                } else {
                    return Err(generation_error(reason));
                }
            }
            AcpFact::Interrupted { .. } => {
                return Err(generation_error("external agent interrupted"));
            }
            AcpFact::Update { .. } => {}
        }
    }
    for command in result.commands {
        send(ctx, args, s, command, None, None).await?;
    }
    if let Some(reason) = result.lost {
        return Err(generation_error(reason));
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
fn expire_events(s: &mut Snapshot, facts: Vec<AcpFact>) -> Vec<ExternalEvent> {
    let mut events = Vec::new();
    for fact in facts {
        if let AcpFact::PermissionExpired { request_id } = fact
            && let Some(id) = s
                .permissions
                .iter()
                .find_map(|(id, p)| (p.request_id == request_id).then(|| id.clone()))
            && let Some(run) = &s.active
        {
            s.permissions.remove(&id);
            events.push(ExternalEvent::InteractionExpired {
                run_id: run.id,
                interaction_id: id,
            });
        }
    }
    events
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
    stop(ctx, args, s).await?;
    if let Some(run) = s.active.take() {
        let outcome = steering::terminal_or(s, Terminal::Cancelled);
        finish(ctx, args, s, run, outcome).await?;
    }
    Ok(())
}

pub(super) async fn stop_process(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &Snapshot,
) -> anyhow::Result<()> {
    transport(ctx, args, s, Operation::Stop).await
}
pub(super) async fn stop(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
) -> anyhow::Result<()> {
    if let Some(instance_id) = s.instance.clone() {
        transport(ctx, args, s, Operation::Stop).await?;
        let run_id = s.active.as_ref().map(|r| r.id);
        drain(ctx, args, s, &instance_id, run_id).await?;
        append(
            ctx,
            args,
            s,
            vec![ExternalEvent::InstanceStopped { instance_id }],
        )
        .await?;
        s.instance = None;
        s.config.retire(&s.driver);
        s.driver = AcpDriver::default();
    }
    Ok(())
}
pub(super) async fn lost(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    reason: String,
) -> anyhow::Result<()> {
    let run_id = s.active.as_ref().map(|r| r.id);
    let (events, mut run) = fence(s, &reason);
    let semantic = s
        .semantic
        .as_ref()
        .is_some_and(|source| Some(source.run_id) == run_id);
    append(ctx, args, s, events).await?;
    if !semantic && let Some((run, outcome)) = run.take() {
        finish(ctx, args, s, run, outcome).await?;
    }
    if let Some(instance_id) = s.instance.clone() {
        let cleanup = async {
            stop_process(ctx, args, s).await?;
            drain(ctx, args, s, &instance_id, run_id).await
        }
        .await;
        if let Err(error) = cleanup {
            if !error.is::<GenerationError>() {
                return Err(error);
            }
            s.warning = Some(error.to_string());
        }
        s.instance = None;
    }
    if let Some((run, outcome)) = run {
        finish(ctx, args, s, run, outcome).await?;
    }
    Ok(())
}

// A generation with an uncertain write may have executed the prompt.
// Remove that run permanently and retain only its terminal observation.
fn fence(s: &mut Snapshot, reason: &str) -> (Vec<ExternalEvent>, Option<(Run, Terminal)>) {
    steering::interrupt(s);
    let transition = s.driver.interrupt();
    let mut events = expire_events(s, transition.facts);
    if let Some(instance_id) = s.instance.clone() {
        events.push(ExternalEvent::InstanceLost {
            instance_id,
            reason: reason.to_owned(),
        });
    }
    let run = s.active.take().map(|run| {
        let outcome = if run.prompted {
            Terminal::Interrupted(reason.to_owned())
        } else {
            Terminal::Failed(reason.to_owned())
        };
        (run, steering::terminal_or(s, outcome))
    });
    (events, run)
}

// Stop takes effect asynchronously at envd. Keep releasing only committed
// output until the terminal tree and its journal end have both settled.
async fn drain(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    instance_id: &str,
    run_id: Option<u64>,
) -> anyhow::Result<()> {
    loop {
        let request = ExternalImportRequest {
            environment_id: args.environment_id.clone(),
            instance_id: instance_id.to_owned(),
            cursor: s.cursor,
            driver: AcpDriver::default(),
            run_id,
            wait_ms: 5_000,
            drain_replay: Some(s.restoring),
        };
        let result = ctx
            .execute_activity(
                WorkflowActivities::external_session_import,
                request,
                crate::activity_options(),
            )
            .await
            .map_err(|e| generation_error(super::super::session::activity_failure_message(&e)))?;
        // A legacy run may already have recorded its terminal event before the
        // cleanup activity first returns a semantic page after a deployment.
        // Advance that instance's checkpoint without reopening a completed run.
        let visible_run = run_id.filter(|id| {
            s.active.as_ref().is_some_and(|run| run.id == *id)
                || s.semantic.as_ref().is_some_and(|run| run.run_id == *id)
        });
        commit_prefix(ctx, args, s, instance_id, visible_run, &result).await?;
        append(ctx, args, s, result.events).await?;
        let advanced = result.cursor > s.cursor;
        s.cursor = result.cursor;
        if result.settled {
            if advanced {
                transport(ctx, args, s, Operation::Ack { through: s.cursor }).await?;
            }
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn receive(
        driver: &mut AcpDriver,
        frame: serde_json::Value,
    ) -> harness::external::acp::AcpTransition {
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
        driver.prompt("first prompt").unwrap();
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
        Snapshot {
            instance: Some("generation-1".into()),
            conversation: Some("s".into()),
            can_restore: true,
            active: Some(Run {
                id: 7,
                submission: None,
                source: RunSource::Input { input: vec![] },
                notify: vec![],
                prompted: true,
                cancel_at: None,
            }),
            permissions: BTreeMap::from([("approval_2".into(), permission.into())]),
            driver,
            ..Default::default()
        }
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
                    interaction_id: "approval_2".into()
                },
                ExternalEvent::InstanceLost {
                    instance_id: "generation-1".into(),
                    reason: "send outcome unknown".into()
                }
            ]
        );
        let (run, outcome) = terminal.unwrap();
        assert!(matches!(
            outcome.event(run.id).0,
            ExternalEvent::RunInterrupted { run_id: 7, .. }
        ));
        assert!(s.active.is_none() && s.queued.is_empty() && s.permissions.is_empty());
        assert!(s.driver.prompt("retry").is_err());
        let mut rolled: Snapshot =
            serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert!(fence(&mut rolled, "retry").1.is_none());
        assert_eq!(rolled.conversation.as_deref(), Some("s"));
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
                interaction_id: "approval_2".into(),
            }]
        );
        assert!(s.permissions.is_empty());
        assert_eq!(transition.commands.len(), 2);
        assert_eq!(transition.commands[0].frame["method"], "session/cancel");
        assert_eq!(transition.commands[1].frame["id"], "callback");
        assert_eq!(
            transition.commands[1].frame["result"]["outcome"]["outcome"],
            "cancelled"
        );
        assert!(s.driver.cancel().unwrap().commands.is_empty());
    }
}
