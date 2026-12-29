//! A controller rebuilt from the session log after its workflow stopped: the
//! in-flight run ends, the recorded process is stopped, and the agent's
//! conversation is loaded again in a fresh process or is lost for good.
use super::*;
use temporalio_client::{UntypedWorkflow, WorkflowTerminateOptions};
use temporalio_common::protos::temporal::api::history::v1::history_event::Attributes;

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3"]
async fn restart_interrupts_the_run_and_loads_the_conversation_in_a_fresh_process()
-> anyhow::Result<()> {
    trial(recovery_peer("resumable"), Trial::Normal, async |ctx| {
        let api = ctx.api.as_ref();
        let held = hold_then_terminate(ctx).await?;
        ensure!(
            restart(ctx).await?,
            "session/restart found the controller running"
        );

        let interrupted = wait_for_terminal_run(api, &ctx.id, &held.id).await?;
        ensure!(
            interrupted.status == api::RunStatus::Failed,
            "{interrupted:?}"
        );
        ensure!(
            interrupted.failure.as_ref().map(|f| f.kind)
                == Some(api::RunFailureKindView::AgentInterrupted),
            "{:?}",
            interrupted.failure
        );
        ensure!(
            ctx.daemon.idle_report().await.running_server_count == 0,
            "the recorded process kept running after the restart"
        );
        let events = history(api, &ctx.id).await?;
        let first = instance_starts(&events);
        let [first] = first.as_slice() else {
            anyhow::bail!("expected one process before the next run, got {first:?}")
        };
        ensure!(
            diagnostics(&events)
                .any(|(id, d)| id == first && matches!(d, Diagnostic::InstanceStopped)),
            "the recorded process was not recorded stopped"
        );
        ensure!(
            !diagnostics(&events).any(|(_, d)| matches!(d, Diagnostic::InstanceLost { .. })),
            "a reachable process was given up on instead of stopped"
        );

        let conversation = fs::read_to_string(ctx.work.join("conversation-id"))?;
        let recall = start_text_run(api, &ctx.id, "recall").await?;
        let recalled = wait_for_terminal_run(api, &ctx.id, &recall.id).await?;
        ensure!(recalled.status == api::RunStatus::Completed, "{recalled:?}");
        let expected = format!("{conversation} restored=True");
        ensure!(
            recalled.output_text.as_deref() == Some(expected.as_str()),
            "{:?}",
            recalled.output_text
        );
        let events = history(api, &ctx.id).await?;
        let starts = instance_starts(&events);
        ensure!(
            starts.len() == 2 && starts[0] != starts[1],
            "the next run did not start a fresh process: {starts:?}"
        );
        ensure!(
            bindings(&events)
                == [
                    (starts[0].clone(), conversation.clone(), false),
                    (starts[1].clone(), conversation, true)
                ],
            "the fresh process did not load the recorded conversation: {:?}",
            bindings(&events)
        );
        ensure!(!events.iter().any(|e| matches!(
            e.kind,
            SessionEventKindView::ExternalConversationLost { .. }
        )));
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3"]
async fn restart_loses_a_conversation_the_agent_cannot_load() -> anyhow::Result<()> {
    trial(recovery_peer("ephemeral"), Trial::Normal, async |ctx| {
        let held = hold_then_terminate(ctx).await?;
        ensure!(restart(ctx).await?);
        // The agent never advertised session/load, so stopping the process
        // takes the conversation with it, and the run that was in it.
        expect_conversation_lost(ctx, &held.id).await?;
        refuses_later_runs_but_reads_and_closes(ctx).await
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3"]
async fn a_failed_conversation_load_after_restart_is_final() -> anyhow::Result<()> {
    trial(recovery_peer("load-fails"), Trial::Normal, async |ctx| {
        let api = ctx.api.as_ref();
        let held = hold_then_terminate(ctx).await?;
        ensure!(restart(ctx).await?);
        // The agent says it can load the conversation, so the restart only
        // interrupts the run; the next run finds the load refused.
        let interrupted = wait_for_terminal_run(api, &ctx.id, &held.id).await?;
        ensure!(
            interrupted.failure.as_ref().map(|f| f.kind)
                == Some(api::RunFailureKindView::AgentInterrupted),
            "{:?}",
            interrupted.failure
        );
        let next = start_text_run(api, &ctx.id, "recall").await?;
        expect_conversation_lost(ctx, &next.id).await?;
        let events = history(api, &ctx.id).await?;
        ensure!(
            instance_starts(&events).len() == 2,
            "the next run did not try a fresh process"
        );
        refuses_later_runs_but_reads_and_closes(ctx).await
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3"]
async fn force_close_without_a_controller_cancels_the_run_and_releases_waiters()
-> anyhow::Result<()> {
    trial(recovery_peer("resumable"), Trial::Normal, async |ctx| {
        let api = ctx.api.as_ref();
        let held = hold_then_terminate(ctx).await?;
        let before = history(api, &ctx.id).await?;
        let [instance] = instance_starts(&before)
            .try_into()
            .map_err(|starts| anyhow::anyhow!("expected one process, got {starts:?}"))?;
        // A reader long-polling the log is parked before the close, and the
        // close's append wakes it rather than its poll timeout.
        let waiter = async {
            wait_for_event(api, &ctx.id, |event| {
                matches!(event, SessionEventKindView::SessionClosed)
            })
            .await
            .map(|()| std::time::Instant::now())
        };
        let close = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let closed = api
                .close_session(api::SessionCloseParams {
                    session_id: ctx.id.to_string(),
                    force: true,
                })
                .await;
            (closed, std::time::Instant::now())
        };
        let (released, (closed, closed_at)) =
            tokio::time::timeout(Duration::from_secs(30), async {
                tokio::join!(waiter, close)
            })
            .await
            .context("force close or its waiter did not finish")?;
        let released_at = released?;
        ensure!(closed?.session.lifecycle_status == api::SessionLifecycleStatus::Closed);
        ensure!(
            released_at.saturating_duration_since(closed_at) < Duration::from_secs(3),
            "the parked reader was not woken by the close"
        );

        let cancelled = wait_for_terminal_run(api, &ctx.id, &held.id).await?;
        ensure!(
            cancelled.status == api::RunStatus::Cancelled,
            "{cancelled:?}"
        );
        let events = history(api, &ctx.id).await?;
        let tail: Vec<_> = events[before.len()..]
            .iter()
            .filter_map(|event| match &event.kind {
                SessionEventKindView::RunCancelled { run_id, .. } => {
                    Some(format!("cancelled {run_id}"))
                }
                SessionEventKindView::ExternalAgentDiagnostic {
                    instance_id,
                    diagnostic: Diagnostic::InstanceLost { .. },
                } => Some(format!("lost {instance_id}")),
                SessionEventKindView::SessionClosed => Some("closed".into()),
                _ => None,
            })
            .collect();
        ensure!(
            tail == [
                format!("cancelled {}", held.id),
                format!("lost {instance}"),
                "closed".into()
            ],
            "unexpected force-close events: {tail:?}"
        );
        wait_until(
            "the force close to stop the recorded process",
            Duration::from_secs(15),
            async || Ok(ctx.daemon.idle_report().await.running_server_count == 0),
        )
        .await?;
        api.delete_session(api::SessionDeleteParams {
            session_id: ctx.id.to_string(),
            soft_delete: false,
            cascade: false,
            shared_only: false,
        })
        .await?;
        let gone = api
            .read_session(api::SessionReadParams {
                session_id: ctx.id.to_string(),
                run_limit: None,
            })
            .await
            .expect_err("a deleted session is not readable");
        ensure!(gone.kind == api::AgentApiErrorKind::NotFound, "{gone:?}");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3; waits out the 60 s idle grace"]
async fn an_idle_restorable_process_is_not_polled_and_retires_after_its_grace() -> anyhow::Result<()>
{
    trial(
        recovery_peer("resumable"),
        Trial::IdleRetirement,
        async |ctx| {
            let api = ctx.api.as_ref();
            let conversation = || fs::read_to_string(ctx.work.join("conversation-id"));
            let first = start_text_run(api, &ctx.id, "recall").await?;
            let first = wait_for_terminal_run(api, &ctx.id, &first.id).await?;
            ensure!(
                first.output_text.as_deref()
                    == Some(&format!("{} restored=False", conversation()?)),
                "{first:?}"
            );
            let idle_from = std::time::Instant::now();
            tokio::time::timeout(
                Duration::from_secs(100),
                wait_for_event(api, &ctx.id, |event| {
                    matches!(
                        event,
                        SessionEventKindView::ExternalAgentDiagnostic {
                            diagnostic: Diagnostic::InstanceStopped,
                            ..
                        }
                    )
                }),
            )
            .await
            .context("the idle process did not retire")??;
            ensure!(
                idle_from.elapsed() >= Duration::from_secs(50),
                "the idle process retired after only {:?}",
                idle_from.elapsed()
            );
            ensure!(ctx.daemon.idle_report().await.running_server_count == 0);

            // Between the retirement timer's start and its firing the controller
            // ran no activity: no journal pump polled the idle process.
            let workflow = ctx.client.get_workflow_handle::<UntypedWorkflow>(
                temporal_workflow::compose_workflow_id(live_universe_id()?, &ctx.id),
            );
            let history = workflow
                .fetch_history(Default::default())
                .into_events()
                .await?;
            let idle_timers: Vec<_> = history
                .iter()
                .enumerate()
                .filter_map(|(index, event)| match &event.attributes {
                    Some(Attributes::TimerStartedEventAttributes(timer))
                        if timer
                            .start_to_fire_timeout
                            .as_ref()
                            .is_some_and(|d| (30..=60).contains(&d.seconds)) =>
                    {
                        Some((index, event.event_id))
                    }
                    _ => None,
                })
                .collect();
            let [(started_at, timer_event)] = idle_timers.as_slice() else {
                anyhow::bail!("expected one idle retirement timer, got {idle_timers:?}")
            };
            let fired_at = history
                .iter()
                .position(|event| {
                    matches!(
                        &event.attributes,
                        Some(Attributes::TimerFiredEventAttributes(fired))
                            if fired.started_event_id == *timer_event
                    )
                })
                .context("the idle retirement timer never fired")?;
            let activities: Vec<_> = history[*started_at..fired_at]
                .iter()
                .filter(|event| {
                    matches!(
                        event.attributes,
                        Some(
                            Attributes::ActivityTaskScheduledEventAttributes(_)
                                | Attributes::ActivityTaskStartedEventAttributes(_)
                                | Attributes::ActivityTaskCompletedEventAttributes(_)
                        )
                    )
                })
                .collect();
            ensure!(
                activities.is_empty(),
                "the controller ran activities while idle: {activities:?}"
            );
            let pump =
                |event: &&temporalio_common::protos::temporal::api::history::v1::HistoryEvent| {
                    matches!(
                        &event.attributes,
                        Some(Attributes::ActivityTaskScheduledEventAttributes(activity))
                            if activity.activity_type.as_ref().is_some_and(|t| t.name
                                == temporal_workflow::ACTIVITY_EXTERNAL_SESSION_PUMP)
                    )
                };
            ensure!(
                history[..*started_at].iter().any(|e| pump(&e)),
                "the run itself was never pumped"
            );

            let second = start_text_run(api, &ctx.id, "recall").await?;
            let second = wait_for_terminal_run(api, &ctx.id, &second.id).await?;
            ensure!(
                second.output_text.as_deref()
                    == Some(&format!("{} restored=True", conversation()?)),
                "{second:?}"
            );
            Ok(())
        },
    )
    .await
}

use api::ExternalAgentDiagnosticView as Diagnostic;

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3"]
async fn a_message_restarts_a_session_that_temporal_does_not_know() -> anyhow::Result<()> {
    trial(recovery_peer("resumable"), Trial::Normal, async |ctx| {
        let api = ctx.api.as_ref();
        let held = hold_then_terminate(ctx).await?;
        forget_live_session(&ctx.client, &ctx.id).await?;
        let recall = start_text_run(api, &ctx.id, "recall").await?;
        let recalled = wait_for_terminal_run(api, &ctx.id, &recall.id).await?;
        ensure!(recalled.status == api::RunStatus::Completed, "{recalled:?}");
        let interrupted = wait_for_terminal_run(api, &ctx.id, &held.id).await?;
        ensure!(
            interrupted.status == api::RunStatus::Failed,
            "{interrupted:?}"
        );
        Ok(())
    })
    .await
}

/// Start a run whose prompt the agent never answers, then stop the
/// session's controller the way an operator or a lost worker would.
async fn hold_then_terminate(ctx: &TrialContext) -> anyhow::Result<api::RunSummaryView> {
    let run = start_text_run(ctx.api.as_ref(), &ctx.id, "hold").await?;
    wait_until(
        "the agent to receive the held prompt",
        Duration::from_secs(25),
        async || Ok(ctx.work.join("holding").exists()),
    )
    .await?;
    ctx.client
        .get_workflow_handle::<UntypedWorkflow>(temporal_workflow::compose_workflow_id(
            live_universe_id()?,
            &ctx.id,
        ))
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("external restart live test")
                .build(),
        )
        .await?;
    ensure!(
        ctx.daemon.idle_report().await.running_server_count == 1,
        "terminating the controller must leave its process to the restart"
    );
    Ok(run)
}

async fn restart(ctx: &TrialContext) -> anyhow::Result<bool> {
    Ok(ctx
        .api
        .restart_session(api::SessionRestartParams {
            session_id: ctx.id.to_string(),
        })
        .await?
        .restarted)
}

async fn expect_conversation_lost(ctx: &TrialContext, run_id: &str) -> anyhow::Result<()> {
    let api = ctx.api.as_ref();
    let failed = wait_for_terminal_run(api, &ctx.id, run_id).await?;
    ensure!(failed.status == api::RunStatus::Failed, "{failed:?}");
    ensure!(
        failed.failure.as_ref().map(|f| f.kind) == Some(api::RunFailureKindView::ConversationLost),
        "{:?}",
        failed.failure
    );
    let events = history(api, &ctx.id).await?;
    let losses = events
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                SessionEventKindView::ExternalConversationLost { .. }
            )
        })
        .count();
    ensure!(losses == 1, "expected one recorded loss, got {losses}");
    ensure!(ctx.daemon.idle_report().await.running_server_count == 0);
    Ok(())
}

async fn refuses_later_runs_but_reads_and_closes(ctx: &TrialContext) -> anyhow::Result<()> {
    let api = ctx.api.as_ref();
    let runs_before = read_session_view(api, &ctx.id).await?.runs.len();
    let refused = start_text_run(api, &ctx.id, "recall")
        .await
        .expect_err("a lost conversation refuses later runs");
    let refused = refused
        .downcast::<api::AgentApiError>()
        .context("refusal is not an API error")?;
    ensure!(
        refused.kind == api::AgentApiErrorKind::ConversationLost,
        "{refused:?}"
    );
    let view = read_session_view(api, &ctx.id).await?;
    ensure!(view.runs.len() == runs_before, "a refused run was recorded");
    ensure!(view.lifecycle_status == api::SessionLifecycleStatus::Open);
    let closed = api
        .close_session(api::SessionCloseParams {
            session_id: ctx.id.to_string(),
            force: false,
        })
        .await?;
    ensure!(closed.session.lifecycle_status == api::SessionLifecycleStatus::Closed);
    Ok(())
}

fn diagnostics(events: &[api::SessionEventView]) -> impl Iterator<Item = (&String, &Diagnostic)> {
    events.iter().filter_map(|event| match &event.kind {
        SessionEventKindView::ExternalAgentDiagnostic {
            instance_id,
            diagnostic,
        } => Some((instance_id, diagnostic)),
        _ => None,
    })
}

fn instance_starts(events: &[api::SessionEventView]) -> Vec<String> {
    diagnostics(events)
        .filter(|(_, d)| matches!(d, Diagnostic::InstanceStarted))
        .map(|(id, _)| id.clone())
        .collect()
}

fn bindings(events: &[api::SessionEventView]) -> Vec<(String, String, bool)> {
    diagnostics(events)
        .filter_map(|(id, d)| match d {
            Diagnostic::ConversationBound {
                conversation_id,
                restored,
            } => Some((id.clone(), conversation_id.clone(), *restored)),
            _ => None,
        })
        .collect()
}
