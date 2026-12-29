use super::*;
use harness::{
    BlobRef, CoreAgentCodec, CoreAgentCommand, CoreAgentEvent, CoreAgentEventProposal,
    CoreAgentState, Promise, PromiseEvent, PromiseId, PromiseOwnership, PromiseResolution,
    PromiseScope, PromiseSource, PromiseStatus, RunEvent, RunId, RunSource,
    storage::{
        AppendSessionEvents, BlobInfo, BlobStoreError, CreateSession, ReadSessionEvents,
        SessionStore,
    },
};
use temporalio_sdk::workflow_replayer::{WorkflowReplayer, WorkflowReplayerOptions};

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_detached_results_survive_restart_and_history_replay() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let (activities, counters) =
        fake_worker_activities_for_run_control(Duration::ZERO, Duration::ZERO, 0).await?;
    run_with_live_worker(
        activities,
        move |client, task_queue, session_id| async move {
            let api = started_session(&client, task_queue, &session_id).await?;
            // Restart requires run history as evidence that setup finished.
            let initial = start_text_run(&api, &session_id, "before detaching").await?;
            let initial = wait_for_terminal_run(&api, &session_id, &initial.id).await?;
            assert_eq!(initial.status, api::RunStatus::Completed);
            let baseline = counters.generations_started();
            terminate(&client, &session_id).await?;
            // Stop before preparation. The first promise fails while stopped and
            // the workflow resolves the second timer after restart.
            let store = pg_store_from_env().await?;
            let opened = read_log(store.as_ref(), &session_id).await?;
            let now = opened.last().expect("initial run").observed_at_ms;
            let mut stopped = temporal_workflow::reduce_session_entries(&opened)?.core_state;
            append(
                store.as_ref(),
                &session_id,
                &mut stopped,
                now,
                vec![timer(1, now), timer(2, now)],
            )
            .await?;
            let error_ref = store.put_bytes(b"detached task failed".to_vec()).await?;
            let first = PromiseId::from_number(1);
            let resolution = CoreAgentCommand::ResolvePromise {
                promise_id: first.clone(),
                resolution: PromiseResolution::Failed {
                    error_ref: Some(error_ref.clone()),
                    summary: None,
                },
            };
            let settlement = harness::admit_command(&stopped, resolution.clone(), now)?;
            // This single append is the crash boundary. No workflow has run
            // since settlement, yet the ordinary queue already owns the work.
            assert_eq!(settlement.len(), 2);
            append(store.as_ref(), &session_id, &mut stopped, now, settlement).await?;
            assert!(stopped.runs.active.is_none());
            let [queued] = stopped.runs.queued.as_slice() else {
                panic!("expected exactly one queued follow-up");
            };
            assert_eq!(queued.run_id, RunId::new(2));
            assert_eq!(queued.submission_id, Some(first.followup_submission_id()));
            assert_eq!(
                queued.source,
                RunSource::DetachedPromise {
                    promise_id: first.clone(),
                    status: PromiseStatus::Failed,
                    payload_ref: None,
                    error_ref: Some(error_ref),
                }
            );
            assert!(harness::admit_command(&stopped, resolution, now)?.is_empty());
            let queued = api
                .read_run(api::RunReadParams {
                    session_id: session_id.to_string(),
                    run_id: "run_2".to_owned(),
                })
                .await?
                .run;
            assert_eq!(queued.status, api::RunStatus::Queued);
            assert_eq!(
                queued.source,
                api::RunViewSource::DetachedPromise {
                    promise_id: first.to_string(),
                }
            );
            assert_eq!(counters.generations_started(), baseline);

            assert!(restart(&api, &session_id).await?);
            for (id, marker) in [("run_2", "detached task failed"), ("run_3", "promise_2")] {
                let run = wait_for_terminal_run(&api, &session_id, id).await?;
                assert_eq!(run.status, api::RunStatus::Completed);
                let api::RunViewSource::Input { items } = run.source else {
                    panic!("{id} did not materialize its detached result");
                };
                assert!(
                    items.iter().any(|item| matches!(
                        item, api::InputItem::Text { text, .. } if text.contains(marker)
                    )),
                    "{id} missing {marker:?} in {items:?}"
                );
            }
            terminate_and_replay(&client, &session_id).await?;
            assert_eq!(counters.generations_started(), baseline + 2);

            // A subsequent run is a barrier for startup work on the next execution.
            assert!(restart(&api, &session_id).await?);
            let next = start_text_run(&api, &session_id, "continue").await?;
            assert_eq!(next.id, "run_4");
            wait_for_terminal_run(&api, &session_id, &next.id).await?;
            let entries = read_log(store.as_ref(), &session_id)
                .await?
                .iter()
                .map(|entry| CoreAgentCodec.decode_entry(entry))
                .collect::<Result<Vec<_>, _>>()?;
            assert_followup_history(&entries)?;
            assert_eq!(counters.generations_started(), baseline + 3);
            terminate_live_session(&client, &session_id, "restart live test cleanup").await;
            Ok(())
        },
    )
    .await
}

async fn terminate_and_replay(client: &Client, session_id: &SessionId) -> anyhow::Result<()> {
    terminate(client, session_id).await?;
    let handle = live_workflow_handle(client, session_id)?;
    WorkflowReplayer::new(
        WorkflowReplayerOptions::new()
            .register_workflow::<temporal_workflow::AgentSessionWorkflow>()?
            .build(),
    )?
    .replay_workflow(handle.fetch_history(Default::default()))
    .await?;
    Ok(())
}

async fn read_log(
    store: &dyn SessionStore,
    session_id: &SessionId,
) -> anyhow::Result<Vec<harness::session::StoredSessionEntry>> {
    let history = store
        .read_after(ReadSessionEvents {
            session_id: session_id.clone(),
            after: None,
            limit: 500,
        })
        .await?;
    assert!(history.complete);
    Ok(history.entries)
}

/// Replay the whole session, including the timer settlement produced by
/// the restarted workflow. Count admissions independently of model calls.
fn assert_followup_history(entries: &[harness::CoreAgentEntry]) -> anyhow::Result<()> {
    let mut state = harness::CoreAgentState::new();
    let mut accepted = Vec::new();
    let mut prepared = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        harness::apply_event(&mut state, entry)?;
        let CoreAgentEvent::Run(event) = &entry.event else {
            continue;
        };
        match event {
            RunEvent::Accepted(run) => {
                let RunSource::DetachedPromise {
                    promise_id, status, ..
                } = &run.source
                else {
                    continue;
                };
                let expected = promise_id.followup_submission_id();
                assert_eq!(run.submission_id.as_ref(), Some(&expected));
                let settlement = &entries[index - 1].event;
                match settlement {
                    CoreAgentEvent::Promise(PromiseEvent::Failed { promise_id: id, .. }) => {
                        assert_eq!(id, promise_id);
                        assert_eq!(*status, PromiseStatus::Failed);
                    }
                    CoreAgentEvent::Promise(PromiseEvent::Resolved { promise_id: id, .. }) => {
                        assert_eq!(id, promise_id);
                        assert_eq!(*status, PromiseStatus::Resolved);
                    }
                    _ => panic!("missing settlement before {promise_id} admission"),
                }
                assert!(
                    state
                        .runs
                        .queued
                        .iter()
                        .any(|queued| queued.run_id == run.run_id)
                );
                accepted.push((promise_id.number(), run.run_id));
            }
            RunEvent::Started { run_id } if accepted.iter().any(|(_, id)| id == run_id) => {
                let active = state.runs.active.as_ref().expect("started follow-up");
                assert!(matches!(active.source, RunSource::DetachedPromise { .. }));
            }
            RunEvent::Prepared {
                run_id,
                input,
                model_facts,
            } if accepted.iter().any(|(_, id)| id == run_id) => {
                let active = state.runs.active.as_ref().expect("preparing active run");
                assert_eq!(active.run_id, *run_id);
                assert!(!input.is_empty());
                assert!(
                    matches!(&active.source, RunSource::Input { input: actual } if actual == input)
                );
                assert_eq!(&active.model_facts, model_facts);
                prepared.push(*run_id);
            }
            _ => {}
        }
    }
    assert_eq!(accepted, [(1, RunId::new(2)), (2, RunId::new(3))]);
    assert_eq!(prepared, [RunId::new(2), RunId::new(3)]);
    Ok(())
}

fn timer(number: u64, fire_at_ms: u64) -> CoreAgentEventProposal {
    let promise = Promise {
        promise_id: PromiseId::from_number(number),
        source: PromiseSource::Timer { fire_at_ms },
        scope: PromiseScope::Session,
        ownership: PromiseOwnership::Model,
        status: PromiseStatus::Pending,
        payload_ref: None,
        error_ref: None,
        deadline_at_ms: None,
        delivered: false,
        notify: true,
        summary: None,
    };
    CoreAgentEventProposal::new(
        Default::default(),
        CoreAgentEvent::Promise(PromiseEvent::Created { promise }),
    )
}

async fn append(
    store: &dyn SessionStore,
    session_id: &SessionId,
    state: &mut CoreAgentState,
    now: u64,
    proposals: Vec<CoreAgentEventProposal>,
) -> anyhow::Result<()> {
    let committed = store
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: state.reduced_to.clone(),
            events: proposals
                .into_iter()
                .map(|p| CoreAgentCodec.encode_uncommitted(&p.into_uncommitted(now)))
                .collect::<Result<Vec<_>, _>>()?,
        })
        .await?;
    for entry in &committed.entries {
        harness::apply_event(state, &CoreAgentCodec.decode_entry(entry)?)?;
    }
    Ok(())
}

// Keep the real result rooted in Postgres. Only the worker reading this
// particular result sees an outage, so it can still store the run failure.
struct UnreadableResult {
    store: Arc<dyn BlobStore>,
    result: BlobRef,
}

#[async_trait]
impl BlobStore for UnreadableResult {
    async fn put_bytes(&self, bytes: Vec<u8>) -> Result<BlobRef, BlobStoreError> {
        self.store.put_bytes(bytes).await
    }

    async fn read_bytes(&self, blob: &BlobRef) -> Result<Vec<u8>, BlobStoreError> {
        if blob == &self.result {
            return Err(BlobStoreError::Store {
                message: "injected result read failure".into(),
            });
        }
        self.store.read_bytes(blob).await
    }

    async fn has_blob(&self, blob: &BlobRef) -> Result<bool, BlobStoreError> {
        self.store.has_blob(blob).await
    }

    async fn stat_blob(&self, blob: &BlobRef) -> Result<BlobInfo, BlobStoreError> {
        self.store.stat_blob(blob).await
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_detached_materialization_failure_after_restart() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let store = pg_store_from_env().await?;
    let result = store
        .put_bytes(b"unreadable detached result".to_vec())
        .await?;
    let activities = WorkerActivities::for_universe(
        live_universe_id()?,
        ActivityState::new(
            store.clone(),
            Arc::new(UnreadableResult {
                store: store.clone(),
                result: result.clone(),
            }),
            Arc::new(temporal_runtime::worker::FakeLlm::new(store.clone())),
            Arc::new(FakeTools::new(store.clone())),
        ),
    );
    run_with_live_worker(
        activities,
        move |client, task_queue, session_id| async move {
            // Restore the other crash boundary, after promotion but before Prepared.
            let now = 1;
            store
                .create_session(CreateSession {
                    session_id: session_id.clone(),
                    display_name_source: None,
                    display_name: None,
                    metadata: Default::default(),
                    origin: None,
                    delete_after_close_ms: None,
                    created_at_ms: now,
                })
                .await?;
            let mut state = CoreAgentState::new();
            let mut open = harness::admit_command(
                &state,
                CoreAgentCommand::OpenSession {
                    config: harness::SessionConfig::new(support::live::openai_live_model()),
                    origin: Default::default(),
                },
                now,
            )?;
            open.push(timer(1, now));
            append(store.as_ref(), &session_id, &mut state, now, open).await?;
            let settlement = harness::admit_command(
                &state,
                CoreAgentCommand::ResolvePromise {
                    promise_id: PromiseId::from_number(1),
                    resolution: PromiseResolution::Resolved {
                        payload_ref: Some(result),
                        summary: None,
                    },
                },
                now,
            )?;
            append(store.as_ref(), &session_id, &mut state, now, settlement).await?;
            let start = harness::plan_next(&state)?;
            append(store.as_ref(), &session_id, &mut state, now, start).await?;
            assert!(
                state
                    .runs
                    .active
                    .as_ref()
                    .is_some_and(|run| run.needs_preparation())
            );

            let api = GatewayAgentApi::builder(client.clone(), store.clone())
                .with_task_queue(task_queue)
                .build();
            assert!(restart(&api, &session_id).await?);
            let run = wait_for_terminal_run(&api, &session_id, "run_1").await?;
            assert_eq!(run.status, api::RunStatus::Failed);
            let failure = run.failure.expect("ordinary terminal run failure");
            assert_eq!(failure.kind, api::RunFailureKindView::Internal);
            assert!(
                failure.message.contains("injected result read failure"),
                "{failure:?}"
            );
            terminate_and_replay(&client, &session_id).await?;
            let history = read_log(store.as_ref(), &session_id).await?;
            let reduced = temporal_workflow::reduce_session_entries(&history)?.core_state;
            assert_eq!(reduced.id_cursors.last_run_id, 1);
            assert!(reduced.runs.active.is_none() && reduced.runs.queued.is_empty());
            assert_eq!(reduced.runs.finished.len(), 1);
            assert!(matches!(
                reduced.runs.finished[0].source,
                RunSource::DetachedPromise { .. }
            ));
            Ok(())
        },
    )
    .await
}
