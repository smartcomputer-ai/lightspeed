use super::*;
use harness::{
    CoreAgentCodec, CoreAgentCommand, CoreAgentEvent, CoreAgentEventProposal, CoreAgentJoins,
    RunEvent, RunId, RunRequestCommand, RunRequestSource, SubmissionId,
    storage::{AppendSessionEvents, SessionStore},
};
use temporal_workflow::{AgentAdmission, AgentSessionWorkflow};
use temporalio_client::{WorkflowQueryOptions, WorkflowSignalOptions};
use temporalio_sdk::workflow_replayer::{WorkflowReplayer, WorkflowReplayerOptions};

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Temporal and PostgreSQL"]
async fn native_receipts_survive_pruning_restart_and_internal_retries() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let (activities, counters) =
        fake_worker_activities_for_run_control(Duration::ZERO, Duration::ZERO, 0).await?;
    run_with_live_worker(
        activities,
        move |client, task_queue, session_id| async move {
            let api = started_session(&client, task_queue, &session_id).await?;
            let start = |id: &str, text: &str| {
                api.start_run(api::RunStartParams {
                    session_id: session_id.to_string(),
                    submission_id: Some(id.to_owned()),
                    source: api::RunStartSource::Input {
                        items: vec![api::InputItem::Text {
                            text: text.to_owned(),
                            provenance_ref: None,
                            origin: None,
                        }],
                    },
                    config: None,
                    notify_on_terminal: None,
                })
            };
            let (first, retry) =
                tokio::join!(start("original", "hello"), start("original", "hello"));
            let first = first?.run;
            assert_eq!(first.id, retry?.run.id);
            wait_for_terminal_run(&api, &session_id, &first.id).await?;
            terminate(&client, &session_id).await?;

            // Advance the actual log past retention without 256 provider calls.
            let store = pg_store_from_env().await?;
            let id = SubmissionId::new("original");
            let entry = store
                .native_submission_event(&session_id, &id)
                .await?
                .unwrap();
            let CoreAgentEvent::Run(RunEvent::Accepted(original)) = entry.event else {
                unreachable!()
            };
            let record = store.load_session(&session_id).await?.unwrap();
            let mut events = Vec::new();
            for n in 2..=257 {
                let run_id = RunId::new(n);
                let submission_id = Some(SubmissionId::new(format!("filler-{n}")));
                let joins = CoreAgentJoins {
                    run_id: Some(run_id),
                    submission_id: submission_id.clone(),
                    ..Default::default()
                };
                for event in [
                    RunEvent::Accepted(harness::AcceptedRunEvent {
                        run_id,
                        submission_id,
                        ..original.clone()
                    }),
                    RunEvent::QueuedCancelled {
                        run_id,
                        requested_by: None,
                    },
                ] {
                    events.push(
                        CoreAgentCodec.encode_uncommitted(
                            &CoreAgentEventProposal::new(joins.clone(), CoreAgentEvent::Run(event))
                                .into_uncommitted(record.updated_at_ms),
                        )?,
                    );
                }
            }
            store
                .append(AppendSessionEvents {
                    session_id: session_id.clone(),
                    expected_head: record.head,
                    events,
                })
                .await?;
            assert!(restart(&api, &session_id).await?);
            assert_eq!(start("original", "hello").await?.run.id, first.id);
            assert_eq!(
                start("original", "changed").await.unwrap_err().kind,
                AgentApiErrorKind::Rejected
            );

            // Skip the gateway preflight. The workflow must recognize both the
            // identical retry and the conflicting retry before tool preparation.
            let handle = live_workflow_handle(&client, &session_id)?;
            let submission = |token: &str, max_turns| {
                let mut config = original.run_config.clone();
                config.max_turns = max_turns;
                AgentAdmission {
                    correlation_token: Some(token.to_owned()),
                    command: CoreAgentCommand::RequestRun(RunRequestCommand {
                        submission_id: Some(id.clone()),
                        source: RunRequestSource::Input {
                            input: original.source.input().to_vec(),
                        },
                        run_config: config,
                        notify_on_terminal: original.notify_on_terminal.clone(),
                        requested_by: None,
                        model_facts: Default::default(),
                        prepare_at_start: false,
                    }),
                }
            };
            handle
                .signal(
                    AgentSessionWorkflow::submit_admissions,
                    vec![
                        submission("same", original.run_config.max_turns),
                        submission("different", Some(7)),
                    ],
                    WorkflowSignalOptions::default(),
                )
                .await?;
            let (left, right) = tokio::join!(start("next", "left"), start("next", "right"));
            let (winner, loser) = match (left, right) {
                (Ok(winner), Err(loser)) | (Err(loser), Ok(winner)) => (winner.run, loser),
                other => panic!("expected exactly one winner: {other:?}"),
            };
            assert_eq!(loser.kind, AgentApiErrorKind::Rejected);
            assert_eq!(winner.id, "run_258");
            wait_for_terminal_run(&api, &session_id, &winner.id).await?;
            let status = handle
                .query(
                    AgentSessionWorkflow::status,
                    (),
                    WorkflowQueryOptions::default(),
                )
                .await?;
            assert!(
                !status
                    .admission_failures
                    .iter()
                    .any(|f| f.correlation_token.as_deref() == Some("same"))
            );
            assert!(status.admission_failures.iter().any(|f| {
                f.correlation_token.as_deref() == Some("different")
                    && f.rejection.as_ref().is_some_and(|r| {
                        r.kind == harness::CommandRejectionKind::DuplicateSubmission
                    })
            }));
            assert_eq!(counters.generations_started(), 2);
            terminate(&client, &session_id).await?;
            WorkflowReplayer::new(
                WorkflowReplayerOptions::new()
                    .register_workflow::<AgentSessionWorkflow>()?
                    .build(),
            )?
            .replay_workflow(handle.fetch_history(Default::default()))
            .await?;
            Ok(())
        },
    )
    .await
}
