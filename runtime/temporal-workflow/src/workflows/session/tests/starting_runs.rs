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

    /// Start the next queued run, which then waits for its preparation.
    fn start(&mut self) -> RunId {
        self.step();
        assert!(run_preparation::is_due(&self.workflow.core_state));
        self.restart();
        self.active_run().run_id
    }

    fn active_run(&self) -> &harness::ActiveRun {
        self.workflow
            .core_state
            .runs
            .active
            .as_ref()
            .expect("active run")
    }

    /// What the lookup answers when nothing has changed but the session identity.
    fn looked_up(&self, identity: Option<&[u8]>) -> crate::RunPreparation {
        let state = &self.workflow.core_state;
        crate::RunPreparation {
            change: None,
            toolset: crate::SessionToolsetPreparation {
                source: crate::SessionToolsetSource::from_state(state).unwrap(),
                declarations: Vec::new(),
                tools: state.tooling.tools.clone(),
                mcp_catalog: None,
            },
            model_facts: harness::RunModelFacts {
                input_limit_tokens: Some(12345),
                ..Default::default()
            },
            context: identity
                .map(|bytes| catalog(harness::SESSION_IDENTITY_CONTEXT_KEY, bytes))
                .into_iter()
                .collect(),
        }
    }

    fn publication(
        &self,
        run_id: RunId,
        input: Vec<ContextEntryInput>,
        prepared: crate::RunPreparation,
    ) -> Result<AppendEventsRequest, api::AgentApiError> {
        run_preparation::publication(
            &self.drive(),
            test_universe(),
            1,
            Some((run_id, input)),
            prepared,
        )
    }

    fn prepare(&mut self, prepared: crate::RunPreparation) {
        let run_id = self.active_run().run_id;
        let batch = self.publication(run_id, Vec::new(), prepared).unwrap();
        assert_eq!(batch.expected_head.as_ref(), self.drive().head());
        self.commit(batch.events);
        self.restart();
        assert!(!run_preparation::is_due(&self.workflow.core_state));
    }

    fn fail(&mut self, message: &[u8]) {
        self.admit(CoreAgentCommand::FailRun {
            run_id: self.active_run().run_id,
            kind: harness::RunFailureKind::Internal,
            message_ref: BlobRef::from_bytes(message),
        });
    }

    fn until_generation(&mut self) -> LlmGenerationRequest {
        for _ in 0..10 {
            match self.drive().next_action_unbounded(1).unwrap() {
                CoreAgentAction::AppendEvents { events, .. } => self.commit(events),
                CoreAgentAction::GenerateLlm { request } => return request,
                other => panic!("expected a generation, got {other:?}"),
            }
        }
        panic!("the run never generated")
    }

    fn open() -> Self {
        let mut session = Self::default();
        session.admit(CoreAgentCommand::OpenSession {
            config: agent_session_args_with_close_on_terminal(false).session_config,
            origin: Default::default(),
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

fn catalog(key: &str, bytes: &[u8]) -> CoreAgentCommand {
    let mut entry = user_input(BlobRef::from_bytes(bytes)).remove(0);
    entry.kind = ContextEntryKind::Catalog {
        title: "Catalog".into(),
    };
    CoreAgentCommand::UpsertContext {
        expected_revision: None,
        key: ContextEntryKey::new(key),
        entry,
    }
}

fn function_tool(name: &str) -> harness::ToolSpec {
    harness::ToolSpec {
        id: harness::ToolId::new(name),
        kind: harness::ToolKind::Function(harness::FunctionToolSpec {
            description_ref: None,
            input_schema_ref: BlobRef::from_bytes(b"schema"),
            output_schema_ref: None,
            strict: None,
            provider_options_ref: None,
        }),
        parallelism: harness::ToolParallelism::ParallelSafe,
        execution: Default::default(),
    }
}

#[test]
fn each_queued_run_is_prepared_at_its_own_start() {
    let mut session = Session::open();
    for submission in [
        "submit_first",
        "submit_second",
        "submit_third",
        "submit_fourth",
    ] {
        session.admit(request_input_run(submission));
    }
    assert!(!run_preparation::is_due(&session.workflow.core_state));
    session.start();
    let request = run_preparation::request(&session.drive(), None).unwrap();
    assert!(request.identity.is_none());
    session.prepare(session.looked_up(Some(b"original")));
    session.fail(b"finish current work");

    // While it waits, the run takes a changed configuration, tools and context at once.
    let run_id = session.start();
    let request = run_preparation::request(&session.drive(), None).unwrap();
    assert_eq!(
        request.identity.unwrap().content.content_ref,
        BlobRef::from_bytes(b"original")
    );
    let prefix = session.workflow.core_state.context.entries.clone();
    let mut changed = session.looked_up(Some(b"renamed"));
    let mut config = changed.toolset.source.config.clone();
    config.model.model = "gpt-changed".into();
    let origin = harness::ConfigOrigin {
        config_revision: 1,
        profile_id: Some("coder".into()),
        profile_revision: Some(2),
    };
    changed.change = Some(crate::ConfigChange::Replaced {
        config: Box::new(config),
        origin: origin.clone(),
    });
    let tool = function_tool("new_tool");
    changed.toolset.tools.insert(tool.id.clone(), tool);
    let head = session.log.len();
    session.prepare(changed);
    assert!(matches!(
        session.log.last().unwrap().event,
        CoreAgentEvent::Run(RunEvent::Prepared { .. })
    ));
    assert_eq!(session.log.len(), head + 4);
    let run = session.active_run();
    assert_eq!(run.run_id, run_id);
    assert_eq!(run.config_revision, 1);
    let lifecycle = &session.workflow.core_state.lifecycle;
    assert_eq!(lifecycle.origin, Some(origin.clone()));
    assert_eq!(run.model_facts.input_limit_tokens, Some(12345));
    let entries = &session.workflow.core_state.context.entries;
    assert!(entries.starts_with(&prefix));
    assert_eq!(
        entries.last().unwrap().supersedes,
        Some(prefix.last().unwrap().entry_id)
    );
    let generation = session.until_generation();
    assert_eq!(generation.run_id, run_id);
    assert_eq!(generation.request.model.model, "gpt-changed");
    assert_eq!(generation.request.tools.len(), 1);
    assert!(
        generation
            .request
            .context
            .entries
            .iter()
            .any(|entry| entry.content.content_ref == BlobRef::from_bytes(b"renamed"))
    );
    session.fail(b"finish current work");

    // A newer one that doesn't fit is recorded, and the run goes on with what there is.
    let run_id = session.start();
    let mut unfit = session.looked_up(None);
    let newer = harness::ConfigOrigin {
        profile_revision: Some(3),
        ..origin.clone()
    };
    unfit.change = Some(crate::ConfigChange::Refused {
        origin: newer.clone(),
        message: "another provider".into(),
    });
    session.prepare(unfit);
    let lifecycle = &session.workflow.core_state.lifecycle;
    assert_eq!(lifecycle.origin, Some(origin));
    assert_eq!(lifecycle.refused.as_ref().unwrap().origin, newer);
    assert_eq!(session.until_generation().run_id, run_id);
    session.fail(b"finish current work");

    // Nothing has changed for the last one, so only its facts are recorded.
    session.start();
    let head = session.log.len();
    session.prepare(session.looked_up(None));
    assert_eq!(session.log.len(), head + 1);
}

#[test]
fn a_publication_is_refused_as_a_whole() {
    let mut session = Session::open();
    session.admit(request_input_run("submit_first"));
    let run_id = session.start();
    let mut refused = session.looked_up(Some(b"identity"));
    refused.model_facts.input_limit_tokens = Some(0);
    assert!(session.publication(run_id, Vec::new(), refused).is_err());
    let mut stale = session.looked_up(None);
    stale.toolset.source.config_revision += 1;
    assert_eq!(
        session
            .publication(run_id, Vec::new(), stale)
            .unwrap_err()
            .kind,
        api::AgentApiErrorKind::Conflict
    );
    assert!(run_preparation::is_due(&session.workflow.core_state));
    assert!(session.workflow.core_state.context.entries.is_empty());
}

/// The lookup saw the text about the machine, and the configuration that leaves the machine
/// takes it along.
#[test]
fn a_session_can_leave_its_machine_with_its_next_run() {
    const MACHINE: &str = "runtime.catalog.environments";
    let mut session = Session::open();
    let here = session
        .workflow
        .core_state
        .lifecycle
        .config
        .clone()
        .unwrap();
    let mut on_a_machine = here.clone();
    on_a_machine.environment = Some(harness::SessionEnvironment {
        environment_id: "build".into(),
        directory: None,
    });
    on_a_machine.environment_use = Some(harness::EnvironmentUse {
        access: harness::EnvironmentAccess::Read,
        instructions: false,
        skills: false,
        mcp_servers: false,
        agents: false,
    });
    session.admit(CoreAgentCommand::ReplaceSessionConfig {
        expected_revision: None,
        config: on_a_machine,
        origin: Default::default(),
    });
    let CoreAgentCommand::UpsertContext { key, mut entry, .. } = catalog(MACHINE, b"build") else {
        unreachable!()
    };
    entry.origin = Some("runtime.environments".into());
    session.admit(CoreAgentCommand::UpsertContext {
        expected_revision: None,
        key: key.clone(),
        entry,
    });
    session.admit(request_input_run("submit_first"));
    session.start();
    let mut prepared = session.looked_up(None);
    prepared.change = Some(crate::ConfigChange::Replaced {
        config: Box::new(here),
        origin: harness::ConfigOrigin {
            config_revision: 2,
            ..Default::default()
        },
    });
    prepared.context.push(CoreAgentCommand::RemoveContext {
        expected_revision: None,
        key: key.clone(),
    });
    session.prepare(prepared);
    let state = &session.workflow.core_state;
    assert!(state.environment().is_none());
    assert!(harness::current_context_entry(state, &key).is_none());
}

/// What the lookup replaces must not be changed next to it. Everything that only steers
/// or queues runs goes on.
#[test]
fn controls_pass_a_preparation_and_other_changes_wait() {
    let mut session = Session::open();
    session.admit(request_input_run("submit_first"));
    let run_id = session.start();
    let workflow = &mut session.workflow;
    workflow.queue_admission(admission(catalog("runtime.catalog.other", b"edit")));
    assert!(!admissions::has_admissible_admissions(workflow));
    assert!(!wait_loop::workflow_state_allows_continue_as_new(workflow));
    for command in [
        request_input_run("submit_next"),
        CoreAgentCommand::CancelRun {
            run_id,
            requested_by: None,
        },
        CoreAgentCommand::CloseSession { force: true },
    ] {
        workflow.queue_admission(admission(command));
        assert!(admissions::has_admissible_admissions(workflow));
        workflow.pending_admissions.pop();
    }
    session.prepare(session.looked_up(None));
    session
        .workflow
        .queue_admission(admission(catalog("runtime.catalog.other", b"edit")));
    assert!(admissions::has_admissible_admissions(&session.workflow));
}

/// Whoever stopped waiting for the run wants a reason that tells their own mistake from
/// a lookup that broke.
#[test]
fn a_failure_says_whether_the_run_was_refused() {
    let refused = run_preparation::PreparationFailure::from(api::AgentApiError::rejected(
        "the model is not allowed",
    ));
    assert!(refused.refused);
    assert_eq!(
        drive::work_refusal_message(&anyhow::Error::new(refused)),
        Some("could not prepare the run: the model is not allowed")
    );
    let broken =
        run_preparation::PreparationFailure::from(api::AgentApiError::internal("no database"));
    assert!(!broken.refused);
}

#[test]
fn detached_run_restarts_at_started_and_prepares_once_from_its_own_snapshot() {
    let mut session = Session::open();
    session.create("promise_1", bound_workflow_source("review"));
    let payload = BlobRef::from_bytes(b"review");
    let resolution = PromiseResolution::Resolved {
        payload_ref: Some(payload.clone()),
        summary: None,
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
    assert!(!run_preparation::is_due(&session.workflow.core_state));
    let run_id = session.start();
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
    let result = run_preparation::detached_result(&pruned).unwrap();
    assert_eq!(result.promise_id, "promise_1");
    assert_eq!(result.status, "resolved");
    assert_eq!(result.payload_ref, Some(payload));
    let summary = BlobRef::from_bytes(b"summary");
    let aggregate = BlobRef::from_bytes(b"result");
    let media =
        harness::media::MediaDescriptor::new(BlobRef::from_bytes(b"image"), "image/png", None)
            .unwrap()
            .context_entry();
    let input = run_preparation::detached_input(
        "Detached promise promise_1 resolved".into(),
        summary.clone(),
        AwaitMaterializationResult {
            result_ref: aggregate.clone(),
            additional_context: vec![media.clone()],
            attachments: vec![],
            visible_ref: None,
        },
    );
    let refs = input
        .iter()
        .map(|entry| &entry.content.content_ref)
        .collect::<Vec<_>>();
    assert_eq!(refs, [&summary, &aggregate, &media.content.content_ref]);
    let prepared = session.looked_up(Some(b"detached"));
    let facts = prepared.model_facts.clone();
    // The input is what the run is about, so it cannot go missing.
    assert!(
        session
            .publication(run_id, Vec::new(), prepared.clone())
            .is_err()
    );
    let request = session
        .publication(run_id, input.clone(), prepared)
        .unwrap();
    session.commit(request.events);
    session.restart();
    let state = &session.workflow.core_state;
    let active = state.runs.active.as_ref().unwrap();
    assert_eq!(active.run_id, run_id);
    assert_eq!(active.source.input(), input);
    assert_eq!(active.model_facts, facts);
    assert!(!run_preparation::is_due(state));
    assert!(state.runs.queued.is_empty());
    assert!(session.workflow.pending_admissions.is_empty());
    assert!(
        session
            .publication(run_id, input, session.looked_up(None))
            .is_err()
    );
    let generation = session.until_generation();
    assert_eq!(generation.run_id, run_id);
    assert!(
        generation
            .request
            .context
            .entries
            .iter()
            .any(|entry| entry.content.content_ref == BlobRef::from_bytes(b"detached"))
    );
}

#[test]
fn cancelling_a_started_detached_run_discards_late_preparation() {
    let mut session = Session::open();
    session.create("promise_1", PromiseSource::Timer { fire_at_ms: 1 });
    session.settle(
        "promise_1",
        PromiseResolution::Resolved {
            payload_ref: None,
            summary: None,
        },
    );
    let run_id = session.start();
    let prepared = session.looked_up(None);
    session.admit(CoreAgentCommand::CancelRun {
        run_id,
        requested_by: None,
    });
    session.restart();
    assert!(!run_preparation::is_due(&session.workflow.core_state));
    assert_eq!(restart::interrupted_run(&session.workflow.core_state), None);
    assert!(
        session
            .publication(run_id, user_input(BlobRef::from_bytes(b"late")), prepared)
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
            summary: None,
        },
    );
    session.settle(
        "promise_2",
        PromiseResolution::Resolved {
            payload_ref: None,
            summary: None,
        },
    );
    let run_id = session.start();
    let result = run_preparation::detached_result(&session.workflow.core_state).unwrap();
    assert_eq!(result.status, "failed");
    assert_eq!(result.error_ref, Some(error));
    let refusal = session
        .publication(run_id, vec![], session.looked_up(None))
        .unwrap_err();
    session.fail(refusal.message.as_bytes());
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
    let next = session.start();
    let result = run_preparation::detached_result(&session.workflow.core_state).unwrap();
    assert_ne!(next, run_id);
    assert_eq!(result.promise_id, "promise_2");
    session.admit(CoreAgentCommand::CloseSession { force: true });
    assert!(!run_preparation::is_due(&session.workflow.core_state));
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
            summary: None,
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
    let resolved = PromiseResolution::Resolved {
        payload_ref: None,
        summary: None,
    };
    session.settle("promise_4", resolved.clone());
    session.settle("promise_3", PromiseResolution::Cancelled);
    session.settle("promise_1", resolved.clone());
    assert!(session.workflow.core_state.runs.queued.is_empty());
    assert!(awaits::has_satisfied_await(&session.workflow));
    session.settle("promise_2", resolved);
    assert_eq!(session.workflow.core_state.runs.queued.len(), 1);
    assert!(!run_preparation::is_due(&session.workflow.core_state));
    assert!(!wait_loop::workflow_state_needs_core_drive_for_state(
        &session.workflow
    ));
}
