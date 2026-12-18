use super::*;
use harness::{PromiseEvent, PromiseId, PromiseResolution};

#[derive(Default)]
struct Session {
    workflow: AgentSessionWorkflow,
    log: Vec<CoreAgentEntry>,
}

impl Session {
    fn append(&mut self, joins: CoreAgentJoins, event: CoreAgentEvent) {
        let entry = CoreAgentEntry {
            position: SessionPosition {
                seq: EventSeq::new(self.log.len() as u64 + 1),
            },
            observed_at_ms: 1,
            joins,
            event,
        };
        drive::apply_appended_entry(&mut self.workflow, &entry).unwrap();
        self.log.push(entry);
    }

    fn admit(&mut self, command: CoreAgentCommand) {
        for proposal in harness::admit_command(&self.workflow.core_state, command, 1).unwrap() {
            self.append(proposal.joins, proposal.event);
        }
    }

    fn drive(&self) -> CoreAgentDrive {
        CoreAgentDrive::from_replayed(
            SessionId::new("session_test"),
            self.workflow.core_state.clone(),
        )
    }

    fn commit(&mut self, events: Vec<harness::storage::UncommittedStoredEvent>) {
        let start = self.log.len() as u64;
        let entries = events
            .into_iter()
            .enumerate()
            .map(|(i, event)| harness::storage::StoredSessionEntry {
                position: SessionPosition {
                    seq: EventSeq::new(start + i as u64 + 1),
                },
                observed_at_ms: event.observed_at_ms,
                joins: event.joins,
                event: event.event,
            })
            .collect();
        for entry in self.drive().resume_appended(entries).unwrap() {
            drive::apply_appended_entry(&mut self.workflow, &entry).unwrap();
            self.log.push(entry);
        }
    }

    fn step(&mut self) {
        let CoreAgentAction::AppendEvents { events, .. } =
            self.drive().next_action_unbounded(1).unwrap()
        else {
            panic!("expected a durable step")
        };
        self.commit(events);
    }

    fn start_events(&self) -> Vec<harness::storage::UncommittedStoredEvent> {
        let CoreAgentAction::AppendEvents { events, .. } =
            self.drive().next_action_unbounded(1).unwrap()
        else {
            panic!("expected a queued start")
        };
        assert!(identity::starts_run(&events));
        events
    }

    fn start_with_identity(&mut self, snapshot: Option<&[u8]>) {
        let publication = snapshot.map(|bytes| {
            let mut entry = user_input(BlobRef::from_bytes(bytes)).remove(0);
            entry.kind = ContextEntryKind::Catalog {
                title: "Session identity".into(),
            };
            CoreAgentCommand::UpsertContext {
                expected_revision: None,
                key: ContextEntryKey::new(harness::SESSION_IDENTITY_CONTEXT_KEY),
                entry,
            }
        });
        let batch =
            identity::prepare_start(&self.drive(), self.start_events(), publication, 1).unwrap();
        assert_eq!(batch.expected_head.as_ref(), self.drive().head());
        assert_eq!(batch.events.len(), if snapshot.is_some() { 2 } else { 1 });
        self.commit(batch.events);
        self.restart();
    }

    fn tools(&self) -> crate::SessionToolsetPreparation {
        crate::SessionToolsetPreparation {
            source: crate::SessionToolsetSource::from_state(&self.workflow.core_state).unwrap(),
            declarations: Vec::new(),
            tools: Default::default(),
            model_facts: harness::RunModelFacts {
                input_limit_tokens: Some(12345),
                ..Default::default()
            },
            mcp_catalog: None,
        }
    }

    fn open() -> Self {
        let mut session = Self::default();
        session.admit(CoreAgentCommand::OpenSession {
            config: agent_session_args_with_close_on_terminal(false).session_config,
        });
        session
    }

    fn create(&mut self, id: &str, source: PromiseSource) {
        self.append(
            Default::default(),
            CoreAgentEvent::Promise(PromiseEvent::Created {
                promise: promise_with_source(
                    id,
                    PromiseStatus::Pending,
                    source,
                    PromiseScope::Session,
                ),
            }),
        );
    }

    fn settle(&mut self, id: &str, resolution: PromiseResolution) {
        self.admit(CoreAgentCommand::ResolvePromise {
            promise_id: PromiseId::new(id),
            resolution,
        })
    }

    // Rebuild solely from recorded activity results or the checkpoint, discarding
    // all workflow-local queues. Neither path can depend on the producer retrying.
    fn restart(&mut self) {
        let entries = self
            .log
            .iter()
            .map(|entry| harness::CoreAgentCodec.encode_entry(entry).unwrap())
            .collect::<Vec<_>>();
        let replay = crate::reduce_session_entries(&entries).unwrap().core_state;
        assert_eq!(replay, self.workflow.core_state);
        // Check a checkpoint immediately before the last append and one at head.
        for cut in [entries.len() - 1, entries.len()] {
            let prefix = crate::reduce_session_entries(&entries[..cut]).unwrap();
            let checkpoint = serde_json::from_slice(&serde_json::to_vec(&prefix).unwrap()).unwrap();
            let restored = crate::reduce_session_entries_from(checkpoint, &entries[cut..]).unwrap();
            assert_eq!(restored.core_state, replay);
        }
        self.workflow = AgentSessionWorkflow {
            core_state: replay,
            ready: true,
            ..Default::default()
        };
    }
}

#[test]
fn session_identity_is_sampled_at_each_queued_start_and_preserves_the_prefix() {
    let mut session = Session::open();
    for submission in ["submit_first", "submit_second", "submit_third"] {
        session.admit(request_input_run(submission));
    }
    assert!(identity::request(&session.drive()).current.is_none());
    session.start_with_identity(Some(b"original"));
    let first = identity::request(&session.drive()).current.unwrap();
    assert_eq!(first.content.content_ref, BlobRef::from_bytes(b"original"));
    for snapshot in [None, Some(&b"renamed"[..])] {
        let run_id = session
            .workflow
            .core_state
            .runs
            .active
            .as_ref()
            .unwrap()
            .run_id;
        session.admit(CoreAgentCommand::FailRun {
            run_id,
            message_ref: BlobRef::from_bytes(b"finish current work"),
        });
        let prefix = session.workflow.core_state.context.entries.clone();
        assert_eq!(
            identity::request(&session.drive()).current.as_ref(),
            Some(&first)
        );
        session.start_with_identity(snapshot);
        let entries = &session.workflow.core_state.context.entries;
        assert!(entries.starts_with(&prefix));
        if snapshot.is_some() {
            assert_eq!(
                entries.last().unwrap().supersedes,
                Some(prefix.last().unwrap().entry_id)
            );
        } else {
            assert_eq!(entries, &prefix);
        }
    }
    let current = identity::request(&session.drive()).current.unwrap();
    assert_eq!(current.content.content_ref, BlobRef::from_bytes(b"renamed"));
    for _ in 0..10 {
        match session.drive().next_action_unbounded(1).unwrap() {
            CoreAgentAction::AppendEvents { events, .. } => {
                assert!(!identity::starts_run(&events));
                session.commit(events);
            }
            CoreAgentAction::GenerateLlm { request } => {
                assert!(
                    request
                        .request
                        .context
                        .entries
                        .iter()
                        .any(|entry| entry.content == current.content)
                );
                return;
            }
            other => panic!("expected generation, got {other:?}"),
        }
    }
    panic!("queued run never generated")
}

#[test]
fn invalid_session_identity_fails_only_the_started_run_and_replays() {
    let mut session = Session::open();
    session.admit(request_input_run("submit_first"));
    session.admit(request_input_run("submit_next"));
    assert!(
        identity::prepare_start(
            &session.drive(),
            session.start_events(),
            Some(CoreAgentCommand::CloseSession { force: true }),
            1
        )
        .is_err()
    );
    let batch = identity::failed_start(
        &session.drive(),
        session.start_events(),
        BlobRef::from_bytes(b"identity read failed"),
        1,
    )
    .unwrap();
    session.commit(batch.events);
    session.restart();
    let runs = &session.workflow.core_state.runs;
    assert!(runs.active.is_none());
    assert_eq!(runs.finished.last().unwrap().status, RunStatus::Failed);
    assert_eq!(runs.queued.len(), 1);
    session.start_with_identity(Some(b"next"));
}

#[test]
fn detached_run_restarts_at_started_and_prepares_once_from_its_own_snapshot() {
    let mut session = Session::open();
    session.create("promise_1", bound_workflow_source("review"));
    let payload = BlobRef::from_bytes(b"review");
    let resolution = PromiseResolution::Resolved {
        payload_ref: Some(payload.clone()),
    };
    let before = session.log.len();
    session.settle("promise_1", resolution.clone());
    session.settle("promise_1", resolution);
    assert_eq!(session.log.len(), before + 2);
    assert!(matches!(
        session.log[before].event,
        CoreAgentEvent::Promise(PromiseEvent::Resolved { .. })
    ));
    assert!(matches!(
        session.log[before + 1].event,
        CoreAgentEvent::Run(RunEvent::Accepted(_))
    ));
    session.restart();
    assert!(wait_loop::workflow_state_needs_core_drive_for_state(
        &session.workflow
    ));
    assert!(detached::pending_input(&session.workflow.core_state).is_none());
    session.start_with_identity(Some(b"detached"));
    assert!(matches!(
        session.log[before + 2].event,
        CoreAgentEvent::Run(RunEvent::Started { .. })
    ));
    assert_eq!(restart::interrupted_run(&session.workflow.core_state), None);
    assert!(wait_loop::workflow_state_needs_core_drive_for_state(
        &session.workflow
    ));
    let mut pruned = session.workflow.core_state.clone();
    pruned.promises = Default::default();
    let (run_id, result) = detached::pending_input(&pruned).unwrap();
    assert_eq!(result.promise_id, "promise_1");
    assert_eq!(result.status, "resolved");
    assert_eq!(result.payload_ref, Some(payload));
    let summary = BlobRef::from_bytes(b"summary");
    let aggregate = BlobRef::from_bytes(b"result");
    let media =
        harness::media::MediaDescriptor::new(BlobRef::from_bytes(b"image"), "image/png", None)
            .unwrap()
            .context_entry();
    let input = detached::input(
        "Detached promise promise_1 resolved".into(),
        summary.clone(),
        AwaitMaterializationResult {
            result_ref: aggregate.clone(),
            additional_context: vec![media.clone()],
            attachments: vec![],
        },
    );
    let refs = input
        .iter()
        .map(|entry| &entry.content.content_ref)
        .collect::<Vec<_>>();
    assert_eq!(refs, [&summary, &aggregate, &media.content.content_ref]);
    let tools = session.tools();
    let facts = tools.model_facts.clone();
    let request = detached::prepare_append(
        &session.drive(),
        test_universe(),
        1,
        run_id,
        input.clone(),
        tools,
    )
    .unwrap();
    session.commit(request.events);
    session.restart();
    let state = &session.workflow.core_state;
    let active = state.runs.active.as_ref().unwrap();
    assert_eq!(active.run_id, run_id);
    assert_eq!(active.source.input(), input);
    assert_eq!(active.model_facts, facts);
    assert!(detached::pending_input(state).is_none());
    assert!(state.runs.queued.is_empty());
    assert!(session.workflow.pending_admissions.is_empty());
    assert!(
        detached::prepare_append(
            &session.drive(),
            test_universe(),
            1,
            run_id,
            input,
            session.tools()
        )
        .is_err()
    );
    for _ in 0..10 {
        match session.drive().next_action_unbounded(1).unwrap() {
            CoreAgentAction::AppendEvents { events, .. } => {
                assert!(!identity::starts_run(&events));
                session.commit(events);
            }
            CoreAgentAction::GenerateLlm { request } => {
                assert_eq!(request.run_id, run_id);
                assert!(
                    request
                        .request
                        .context
                        .entries
                        .iter()
                        .any(|entry| entry.content.content_ref == BlobRef::from_bytes(b"detached"))
                );
                return;
            }
            other => panic!("expected the prepared run to generate, got {other:?}"),
        }
    }
    panic!("prepared input never reached the model")
}

#[test]
fn cancelling_a_started_detached_run_discards_late_preparation() {
    let mut session = Session::open();
    session.create("promise_1", PromiseSource::Timer { fire_at_ms: 1 });
    session.settle(
        "promise_1",
        PromiseResolution::Resolved { payload_ref: None },
    );
    session.step();
    let (run_id, _) = detached::pending_input(&session.workflow.core_state).unwrap();
    let tools = session.tools();
    session.admit(CoreAgentCommand::CancelRun {
        run_id,
        requested_by: None,
    });
    session.restart();
    assert!(detached::pending_input(&session.workflow.core_state).is_none());
    assert_eq!(restart::interrupted_run(&session.workflow.core_state), None);
    assert!(
        detached::prepare_append(
            &session.drive(),
            test_universe(),
            1,
            run_id,
            user_input(BlobRef::from_bytes(b"late")),
            tools
        )
        .is_err()
    );
    session.step();
    assert_eq!(
        session
            .workflow
            .core_state
            .runs
            .finished
            .last()
            .unwrap()
            .status,
        RunStatus::Cancelled
    );
    assert!(!wait_loop::workflow_state_needs_core_drive_for_state(
        &session.workflow
    ));
}

#[test]
fn refused_preparation_fails_only_the_active_run_and_replays() {
    let mut session = Session::open();
    session.create("promise_1", bound_workflow_source("job"));
    session.create("promise_2", bound_workflow_source("child"));
    let error = BlobRef::from_bytes(b"job failed");
    session.settle(
        "promise_1",
        PromiseResolution::Failed {
            error_ref: Some(error.clone()),
        },
    );
    session.settle(
        "promise_2",
        PromiseResolution::Resolved { payload_ref: None },
    );
    session.step();
    let (run_id, result) = detached::pending_input(&session.workflow.core_state).unwrap();
    assert_eq!(result.status, "failed");
    assert_eq!(result.error_ref, Some(error));
    let refusal = detached::prepare_append(
        &session.drive(),
        test_universe(),
        1,
        run_id,
        vec![],
        session.tools(),
    )
    .unwrap_err();
    let failure = anyhow::Error::new(detached::PreparationFailure(refusal.message));
    let message = drive::work_refusal_message(&failure).unwrap();
    session.admit(CoreAgentCommand::FailRun {
        run_id,
        message_ref: BlobRef::from_bytes(message.as_bytes()),
    });
    session.restart();
    assert_eq!(
        session
            .workflow
            .core_state
            .runs
            .finished
            .last()
            .unwrap()
            .status,
        RunStatus::Failed
    );
    assert!(!drive::should_close_on_terminal(
        &agent_session_args_with_close_on_terminal(true),
        &session.workflow.core_state
    ));
    session.step();
    let (next, result) = detached::pending_input(&session.workflow.core_state).unwrap();
    assert_ne!(next, run_id);
    assert_eq!(result.promise_id, "promise_2");
    session.admit(CoreAgentCommand::CloseSession { force: true });
    assert!(detached::pending_input(&session.workflow.core_state).is_none());
    session.restart();
    assert_eq!(
        session.workflow.core_state.lifecycle.status,
        CoreAgentStatus::Closed
    );
}

#[test]
fn historical_settlement_without_acceptance_never_creates_work_on_restart() {
    let mut session = Session::open();
    session.create("promise_1", PromiseSource::Timer { fire_at_ms: 1 });
    session.append(
        Default::default(),
        CoreAgentEvent::Promise(PromiseEvent::Resolved {
            promise_id: PromiseId::from_number(1),
            payload_ref: None,
        }),
    );
    session.restart();
    assert!(!wait_loop::workflow_state_needs_core_drive_for_state(
        &session.workflow
    ));
    assert!(session.workflow.pending_admissions.is_empty());
}

#[test]
fn parked_wait_consumes_its_result_and_other_detached_results_still_queue() {
    let mut workflow =
        workflow_with_parked_tool_batch(await_spec(&["promise_1"], harness::AwaitMode::All, None));
    workflow.core_state.lifecycle.status = CoreAgentStatus::Open;
    workflow.core_state.lifecycle.config =
        Some(agent_session_args_with_close_on_terminal(false).session_config);
    workflow.core_state.id_cursors.last_run_id = 1;
    workflow.core_state.reduced_to = None;
    let mut session = Session {
        workflow,
        log: Vec::new(),
    };
    session.create("promise_1", bound_workflow_source("awaited"));
    session.create("promise_2", bound_workflow_source("other"));
    session.create("promise_3", bound_workflow_source("cancelled"));
    let mut joined = promise_with_source(
        "promise_4",
        PromiseStatus::Pending,
        bound_workflow_source("joined"),
        PromiseScope::Run {
            run_id: RunId::new(1),
        },
    );
    joined.ownership = harness::PromiseOwnership::Runtime;
    session.append(
        Default::default(),
        CoreAgentEvent::Promise(PromiseEvent::Created { promise: joined }),
    );
    let resolved = PromiseResolution::Resolved { payload_ref: None };
    session.settle("promise_4", resolved.clone());
    session.settle("promise_3", PromiseResolution::Cancelled);
    session.settle("promise_1", resolved.clone());
    assert!(session.workflow.core_state.runs.queued.is_empty());
    assert!(awaits::has_satisfied_await(&session.workflow));
    session.settle("promise_2", resolved);
    assert_eq!(session.workflow.core_state.runs.queued.len(), 1);
    assert!(detached::pending_input(&session.workflow.core_state).is_none());
    assert!(!wait_loop::workflow_state_needs_core_drive_for_state(
        &session.workflow
    ));
}
