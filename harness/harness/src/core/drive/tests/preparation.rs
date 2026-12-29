use super::*;
use crate::{RunFailureKind, RunModelFacts};

fn request(submission_id: &str, input: &[u8]) -> CoreAgentCommand {
    let CoreAgentCommand::RequestRun(mut request) = request_run_command(
        Some(crate::SubmissionId::new(submission_id)),
        user_input(BlobRef::from_bytes(input)),
        run_config(),
    ) else {
        unreachable!()
    };
    request.prepare_at_start = true;
    CoreAgentCommand::RequestRun(request)
}

fn prepare(run_id: RunId, model_facts: RunModelFacts) -> CoreAgentCommand {
    CoreAgentCommand::PrepareRun {
        run_id,
        input: Vec::new(),
        model_facts,
    }
}

fn facts() -> RunModelFacts {
    RunModelFacts {
        input_limit_tokens: Some(8192),
        ..Default::default()
    }
}

fn replace_config(logged: &LoggedDrive, model: &str) -> CoreAgentCommand {
    let mut config = logged.drive.state().lifecycle.config.clone().unwrap();
    config.model.model = model.to_owned();
    CoreAgentCommand::ReplaceSessionConfig {
        origin: Default::default(),
        expected_revision: None,
        config,
    }
}

fn refusal(logged: &mut LoggedDrive, command: CoreAgentCommand) -> CommandRejectionKind {
    rejection_of(logged.drive.admit_command(command, 50).unwrap_err()).kind
}

/// Start the next queued run, which then waits.
fn start(logged: &mut LoggedDrive) -> RunId {
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    let run = logged.drive.state().runs.active.as_ref().expect("active");
    assert!(run.needs_preparation());
    run.run_id
}

#[test]
fn a_started_run_takes_a_changed_session_until_it_is_prepared() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.admit(request("first", b"first"));
    // Nothing may change while a run only waits in the queue.
    let change = replace_config(&logged, "gpt-new");
    assert_eq!(
        refusal(&mut logged, change.clone()),
        CommandRejectionKind::ActiveWork
    );
    logged.admit(request("second", b"second"));
    let run_id = start(&mut logged);

    let tool = test_tool_spec("new_tool");
    logged.admit(CoreAgentCommand::PatchTools {
        expected_revision: None,
        patch: crate::ToolPatch {
            upsert: vec![tool],
            remove: Vec::new(),
        },
    });
    logged.admit(change);
    logged.admit(CoreAgentCommand::UpsertContext {
        expected_revision: None,
        key: ContextEntryKey::new(TEST_CATALOG_KEY),
        entry: catalog_input(BlobRef::from_bytes(b"catalog")),
    });
    logged.admit(prepare(run_id, facts()));
    logged.assert_replays(|_| {});

    let state = logged.drive.state();
    let run = state.runs.active.as_ref().unwrap();
    assert!(!run.needs_preparation());
    assert_eq!(run.model_facts, facts());
    assert_eq!(state.lifecycle.config_revision, 1);
    assert_eq!(run.config_revision, 1);
    // It is still the run that was submitted.
    assert!(state.runs.prepared_submission_digest.is_none());
    assert!(
        crate::admit_command(state, request("first", b"first"), 50)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        refusal(&mut logged, request("first", b"other")),
        CommandRejectionKind::DuplicateSubmission
    );
    assert_eq!(
        refusal(&mut logged, prepare(run_id, facts())),
        CommandRejectionKind::Conflict
    );
    let late = replace_config(&logged, "gpt-late");
    assert_eq!(
        refusal(&mut logged, late.clone()),
        CommandRejectionKind::ActiveWork
    );

    let generation = logged.until_generate();
    assert_eq!(generation.run_id, run_id);
    assert_eq!(generation.request.model.model, "gpt-new");
    assert_eq!(
        generation
            .request
            .context
            .entries
            .iter()
            .map(|entry| entry.content.content_ref.clone())
            .collect::<Vec<_>>(),
        [
            BlobRef::from_bytes(b"catalog"),
            BlobRef::from_bytes(b"first")
        ]
    );
    assert_eq!(refusal(&mut logged, late), CommandRejectionKind::ActiveWork);
    logged.resume(final_turn(&generation));
    // The next run is prepared for itself.
    assert_ne!(start(&mut logged), run_id);
    logged.assert_replays(|_| {});
}

#[test]
fn a_refused_preparation_fails_its_run_and_the_next_one_starts() {
    let mut logged = LoggedDrive::open(config(), &[]);
    let CoreAgentCommand::RequestRun(mut image) = request("image", b"look") else {
        unreachable!()
    };
    let crate::RunRequestSource::Input { input } = &mut image.source;
    input.push(media_input("image/png"));
    logged.admit(CoreAgentCommand::RequestRun(image));
    logged.admit(request("next", b"next"));
    let run_id = start(&mut logged);
    let text_only = RunModelFacts {
        input_types: input_types(&[crate::ModelInputType::Text]),
        ..Default::default()
    };
    assert_eq!(
        refusal(&mut logged, prepare(run_id, text_only)),
        CommandRejectionKind::InputTypeUnsupported
    );
    // Only a detached run gets its input here.
    assert_eq!(
        refusal(
            &mut logged,
            CoreAgentCommand::PrepareRun {
                run_id,
                input: user_input(BlobRef::from_bytes(b"other")),
                model_facts: facts(),
            }
        ),
        CommandRejectionKind::Invalid
    );
    logged.steer(run_id, b"steered");
    logged.admit(CoreAgentCommand::FailRun {
        run_id,
        kind: RunFailureKind::RequestRejected,
        message_ref: BlobRef::from_bytes(b"text only"),
    });
    let failure = logged.last_run().failure.as_ref().unwrap();
    assert_eq!(failure.kind, RunFailureKind::RequestRejected);
    let next = start(&mut logged);
    logged.admit(prepare(next, facts()));
    // The refused input shows up in the conversation and is withdrawn at once. The
    // steering stays, as for any run.
    let withdrawn = logged.log.iter().any(|entry| {
        matches!(
            &entry.event,
            CoreAgentEvent::Context(ContextEvent::EntriesRemoved {
                entry_ids,
                reason: crate::ContextRemovalReason::InputRejected,
                ..
            }) if entry_ids.len() == 2
        )
    });
    assert!(withdrawn);
    let generation = logged.until_generate();
    assert_eq!(
        generation
            .request
            .context
            .entries
            .iter()
            .map(|entry| entry.content.content_ref.clone())
            .collect::<Vec<_>>(),
        [
            BlobRef::from_bytes(b"steered"),
            BlobRef::from_bytes(b"next")
        ]
    );
    logged.assert_replays(|_| {});
}

/// Nobody refused the run, so the next one sees what it was asked.
#[test]
fn input_stays_when_a_lookup_broke() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.admit(request("first", b"first"));
    logged.admit(request("next", b"next"));
    let run_id = start(&mut logged);
    logged.admit(CoreAgentCommand::FailRun {
        run_id,
        kind: RunFailureKind::Internal,
        message_ref: BlobRef::from_bytes(b"no database"),
    });
    let next = start(&mut logged);
    logged.admit(prepare(next, facts()));
    let generation = logged.until_generate();
    let entries = &generation.request.context.entries;
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.content.content_ref.clone())
            .collect::<Vec<_>>(),
        [BlobRef::from_bytes(b"first"), BlobRef::from_bytes(b"next")]
    );
    logged.assert_replays(|_| {});
}

fn context_refs(logged: &LoggedDrive) -> Vec<BlobRef> {
    let entries = &logged.drive.state().context.entries;
    entries
        .iter()
        .map(|entry| entry.content.content_ref.clone())
        .collect()
}

/// However it is cancelled, the next run sees what was asked.
#[test]
fn a_run_cancelled_during_its_preparation_leaves_its_input() {
    let cancel = |run_id| CoreAgentCommand::CancelRun {
        run_id,
        requested_by: None,
    };
    let force = |run_id| CoreAgentCommand::ForceCancelRun { run_id };
    for (first, second) in [
        (Some(cancel as fn(RunId) -> _), None),
        (Some(force as fn(RunId) -> _), None),
        (
            Some(cancel as fn(RunId) -> _),
            Some(force as fn(RunId) -> _),
        ),
    ] {
        let mut logged = LoggedDrive::open(config(), &[]);
        logged.admit(request("first", b"first"));
        let run_id = start(&mut logged);
        for command in first.into_iter().chain(second) {
            logged.admit(command(run_id));
        }
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
        assert_eq!(logged.last_run().status, RunStatus::Cancelled);
        assert_eq!(context_refs(&logged), [BlobRef::from_bytes(b"first")]);

        logged.admit(request("next", b"next"));
        let next = start(&mut logged);
        logged.admit(prepare(next, facts()));
        logged.until_generate();
        assert_eq!(
            context_refs(&logged),
            [BlobRef::from_bytes(b"first"), BlobRef::from_bytes(b"next")]
        );
        logged.assert_replays(|_| {});
    }
}

#[test]
fn a_session_closed_by_force_keeps_the_input_of_an_unprepared_run() {
    let mut logged = LoggedDrive::open(compaction_config(), &[]);
    logged.request_run(b"earlier");
    let generation = logged.until_generate();
    logged.resume(final_turn(&generation));
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    logged.admit(request("next", b"next"));
    start(&mut logged);
    // Abandoning the compaction changes the context first.
    logged.admit(CoreAgentCommand::CompactContext);
    assert!(logged.drive.state().context.compaction.is_queued());
    logged.admit(CoreAgentCommand::CloseSession { force: true });
    assert_eq!(
        context_refs(&logged).last(),
        Some(&BlobRef::from_bytes(b"next"))
    );
    logged.assert_replays(|_| {});
}

/// The run was asked for something it can do. Its request says that the attachment is left
/// out.
#[test]
fn steering_that_the_model_cannot_read_does_not_fail_the_preparation() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.admit(request("first", b"first"));
    let run_id = start(&mut logged);
    logged.admit(CoreAgentCommand::RequestRunSteering {
        run_id,
        submission_id: crate::SubmissionId::new("steer"),
        input: vec![media_input("image/png")],
        requested_by: None,
    });
    let text_only = RunModelFacts {
        input_types: input_types(&[crate::ModelInputType::Text]),
        ..Default::default()
    };
    logged.admit(prepare(run_id, text_only));
    let generation = logged.until_generate();
    assert_eq!(generation.request.context.entries.len(), 2);
    // Now it is known, so whoever sends another one hears it at once.
    let late = CoreAgentCommand::RequestRunSteering {
        run_id,
        submission_id: crate::SubmissionId::new("late"),
        input: vec![media_input("image/png")],
        requested_by: None,
    };
    assert_eq!(
        refusal(&mut logged, late),
        CommandRejectionKind::InputTypeUnsupported
    );
    logged.assert_replays(|_| {});
}

#[test]
fn a_compaction_waits_until_the_run_is_prepared() {
    let mut logged = LoggedDrive::open(compaction_config(), &[]);
    logged.request_run(b"earlier");
    let generation = logged.until_generate();
    logged.resume(final_turn(&generation));
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    logged.admit(request("next", b"next"));
    let run_id = start(&mut logged);
    logged.admit(CoreAgentCommand::CompactContext);
    assert!(logged.drive.state().context.compaction.is_queued());
    logged.admit(CoreAgentCommand::UpsertContext {
        expected_revision: None,
        key: ContextEntryKey::new(TEST_CATALOG_KEY),
        entry: catalog_input(BlobRef::from_bytes(b"catalog")),
    });
    logged.admit(prepare(run_id, facts()));
    assert!(matches!(
        logged.pump(),
        CoreAgentAction::CompactContext { .. }
    ));
    logged.assert_replays(|_| {});
}

/// Until its facts are known, a session shows what it showed while it was idle.
#[test]
fn an_unprepared_run_does_not_change_the_shown_capacity() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.admit(run_with_facts(
        user_input(BlobRef::from_bytes(b"earlier")),
        facts(),
    ));
    let generation = logged.until_generate();
    logged.resume(final_turn(&generation));
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert_eq!(
        crate::compaction_input_limit_tokens(logged.drive.state()),
        Some(8192)
    );
    logged.admit(request("next", b"next"));
    start(&mut logged);
    assert_eq!(
        crate::compaction_input_limit_tokens(logged.drive.state()),
        Some(8192)
    );
}

/// Logs from before runs were prepared at their start: a run was accepted with its facts
/// and starts its first turn at once, and only a detached one has a `Prepared` event.
#[test]
fn older_logs_replay_without_a_preparation() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.admit(run_with_facts(
        user_input(BlobRef::from_bytes(b"input")),
        facts(),
    ));
    let generation = logged.until_generate();
    let accepted = logged
        .log
        .iter()
        .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
        .find(|entry| entry.event.kind == crate::event_kind::RUN_ACCEPTED)
        .unwrap();
    assert!(
        !accepted
            .event
            .payload
            .to_string()
            .contains("prepare_at_start")
    );
    assert_eq!(
        logged
            .drive
            .state()
            .runs
            .active
            .as_ref()
            .unwrap()
            .model_facts,
        facts()
    );
    logged.resume(final_turn(&generation));
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    logged.assert_replays(|_| {});
}

#[test]
fn a_run_goes_on_with_the_old_configuration_when_a_newer_one_is_refused() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.admit(request("first", b"first"));
    let refuse = |profile_revision| CoreAgentCommand::RefuseSessionConfig {
        origin: crate::ConfigOrigin {
            config_revision: 1,
            profile_id: Some("coder".to_owned()),
            profile_revision: Some(profile_revision),
        },
        message: "the profile has another provider".to_owned(),
    };
    // As for a replacement, nothing is decided while a run only waits in the queue.
    assert_eq!(
        refusal(&mut logged, refuse(2)),
        CommandRejectionKind::ActiveWork
    );
    let run_id = start(&mut logged);
    logged.admit(refuse(2));
    logged.admit(prepare(run_id, facts()));
    logged.assert_replays(|_| {});
    let lifecycle = &logged.drive.state().lifecycle;
    assert_eq!(lifecycle.config_revision, 0);
    assert!(lifecycle.refused.is_some());
    assert_eq!(
        refusal(&mut logged, refuse(3)),
        CommandRejectionKind::ActiveWork
    );
    let generation = logged.until_generate();
    assert_eq!(generation.request.model, config().model);
}
