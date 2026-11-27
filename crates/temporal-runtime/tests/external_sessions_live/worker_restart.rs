//! Lose the successful activity reply between the PostgreSQL commit and the
//! next envd acknowledgement. A new worker must claim the retry on the same queue.
use super::*;
use environment_client::{ConnectOptions, DataClient};
use environment_protocol::{
    data::agent::{AgentJournalEntry, ReadAgentParams},
    handshake::ImplementationInfo,
    ids::AgentInstanceId,
};
use std::{
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
};
use temporal_workflow::{
    ExternalCommitRequest, ExternalSessionWorkflow, TemporalConnectionConfig, connect_temporal,
};
use temporalio_client::Client;
use temporalio_sdk::{
    Worker, WorkerOptions,
    interceptors::{ActivityInboundInterceptor, ExecuteActivityInput, ExecuteActivityOutput, Next},
};
use tokio::sync::Notify;

// The scripted peer emits initialize, session/new, tool_call, then tool_call_update.
const TOOL_RESULT_SEQ: u64 = 4;

#[derive(Clone, Default)]
pub(super) struct Restart(Arc<RestartPoint>);

#[derive(Default)]
struct RestartPoint {
    committed: Notify,
    replace: Notify,
    release_result: Notify,
    replacement_retried: AtomicBool,
}

struct CommitInterceptor {
    restart: Restart,
    original_worker: bool,
}

impl ActivityInboundInterceptor for CommitInterceptor {
    fn execute_activity<'a>(
        &'a self,
        input: ExecuteActivityInput,
        next: Next<'a, ExecuteActivityInput, ExecuteActivityOutput<'a>>,
    ) -> ExecuteActivityOutput<'a> {
        let target = input.args_ref::<ExternalCommitRequest>().is_some_and(|r| {
            !r.replay
                && r.run_id.is_some()
                && r.from < TOOL_RESULT_SEQ
                && r.through >= TOOL_RESULT_SEQ
        });
        let attempt = input.activity_info().attempt;
        let execute = next.run(input);
        Box::pin(async move {
            let result = execute.await?;
            if target && self.original_worker {
                self.restart.0.committed.notify_one();
                self.restart.0.release_result.notified().await;
                return Err(anyhow::anyhow!(
                    "injected lost acknowledgement of committed journal page"
                )
                .into());
            }
            if target && attempt > 1 {
                self.restart
                    .0
                    .replacement_retried
                    .store(true, Ordering::SeqCst);
            }
            Ok(result)
        })
    }
}

pub(super) async fn run_workers<F, Fut>(
    gateway: EnvironmentGatewayClientConfig,
    restart: Restart,
    client_body: F,
) -> anyhow::Result<()>
where
    F: FnOnce(Client, String, SessionId) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let queue = format!("external-restart-{}", uuid::Uuid::new_v4().simple());
    let session = SessionId::new(format!("session_{}", uuid::Uuid::new_v4().simple()));
    let runtime = temporal_runtime::worker::worker_runtime()?;
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let make_worker = async |original_worker| -> anyhow::Result<Worker> {
        let state = fake_activity_state()
            .await?
            .with_environment_gateway(gateway.clone());
        let options = WorkerOptions::new(queue.clone())
            .register_workflow::<ExternalSessionWorkflow>()?
            .register_activities(WorkerActivities::for_universe(live_universe_id()?, state))
            .activity_inbound_interceptor(CommitInterceptor {
                original_worker,
                restart: restart.clone(),
            })
            .build();
        Ok(Worker::new(&runtime, client.clone(), options)?)
    };

    let body = temporal_runtime::gateway::request_context::with_request_context(
        local_request_context().await?,
        Box::pin(client_body(client.clone(), queue.clone(), session)),
    );
    let mut body = Box::pin(bounded_live_test(
        "external worker restart",
        LIVE_TEST_BUDGET,
        body,
    ));
    for original in [true, false] {
        let mut worker = make_worker(original).await?;
        let stop = worker.shutdown_handle();
        let mut run = Box::pin(worker.run());
        let completed = tokio::select! {
            stopped = run.as_mut() => anyhow::bail!("worker stopped unexpectedly: {stopped:?}"),
            result = &mut body => Some(result),
            () = restart.0.replace.notified(), if original => None,
        };
        stop();
        if original {
            // Stop polling before returning the retryable failure. Only the
            // replacement can receive the activity retry and replay this workflow.
            restart.0.release_result.notify_one();
        }
        tokio::time::timeout(Duration::from_secs(15), run).await??;
        if let Some(result) = completed {
            return result;
        }
    }
    unreachable!("replacement runs until client completion")
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3 for the scripted ACP agent"]
async fn replacement_worker_recovers_a_committed_page_before_envd_ack() -> anyhow::Result<()> {
    let restart = Restart::default();
    trial(
        recovery_peer("gated-tool"),
        Trial::Restart(restart.clone()),
        async |ctx: &TrialContext| {
            let api = ctx.api.as_ref();
            let run = start_text_run(api, &ctx.id, "append one line").await?;
            fs::write(ctx.work.join("release-tool"), "")?;
            restart.0.committed.notified().await;

            let committed = inspect_commit_before_ack(ctx).await;
            restart.0.replace.notify_one();
            let result_cursor = committed?;
            let done = wait_for_terminal_run(api, &ctx.id, &run.id).await?;
            ensure!(
                done.status == api::RunStatus::Completed
                    && done.output_text.as_deref() == Some("Recorded once.")
            );
            ensure!(
                restart.0.replacement_retried.load(Ordering::SeqCst),
                "replacement worker missed the activity retry"
            );
            let after = history(api, &ctx.id).await?;
            ensure!(
                tool_result(&after)? == result_cursor,
                "retry changed the durable tool result"
            );
            ensure!(
                after
                    .iter()
                    .filter(|entry| matches!(
                        entry.kind,
                        SessionEventKindView::ExternalInstanceStarted { .. }
                    ))
                    .count()
                    == 1
            );
            ensure!(fs::read_to_string(ctx.work.join("effects"))? == "one line\n");
            Ok(())
        },
    )
    .await
}

async fn inspect_commit_before_ack(ctx: &TrialContext) -> anyhow::Result<api::EventCursor> {
    let before = history(&ctx.api, &ctx.id).await?;
    let instance_id = before
        .iter()
        .find_map(|entry| match &entry.kind {
            SessionEventKindView::ExternalInstanceStarted { instance_id } => Some(instance_id),
            _ => None,
        })
        .context("missing started agent")?;
    let result_cursor = tool_result(&before)?;
    ensure!(fs::read_to_string(ctx.work.join("effects"))? == "one line\n");

    let options = ConnectOptions::new(ImplementationInfo::new("worker-restart-test")?);
    let (daemon, _) =
        DataClient::connect_initialized(&format!("unix://{}", ctx.socket.display()), options)
            .await?;
    let journal = daemon
        .read_agent(&ReadAgentParams {
            instance_id: AgentInstanceId::new(instance_id)?,
            after: TOOL_RESULT_SEQ - 1,
            ack: None,
            max_entries: 1,
            wait_ms: 0,
            stderr_tail_bytes: 0,
        })
        .await?;
    let [AgentJournalEntry::Message { seq, data, .. }] = journal.entries.as_slice() else {
        anyhow::bail!("envd released the tool result before the worker reported its commit")
    };
    let native: serde_json::Value = serde_json::from_slice(data.as_bytes())?;
    ensure!(
        *seq == TOOL_RESULT_SEQ
            && native["params"]["update"]["toolCallId"] == "append"
            && native["params"]["update"]["status"] == "completed"
    );

    Ok(result_cursor)
}

fn tool_result(events: &[api::SessionEventView]) -> anyhow::Result<api::EventCursor> {
    let mut results = events.iter().filter(|entry| matches!(&entry.kind,
        SessionEventKindView::ExternalTranscriptItemCommitted { item }
        if item.kind == api::ExternalTranscriptItemKindView::ToolResult && item.native_id.as_deref() == Some("append")
            && item.status.as_deref() == Some("completed") && item.text.as_deref() == Some("applied")
    ));
    let result = results.next().context("missing committed tool result")?;
    ensure!(results.next().is_none(), "duplicate tool result");
    Ok(result.cursor)
}
