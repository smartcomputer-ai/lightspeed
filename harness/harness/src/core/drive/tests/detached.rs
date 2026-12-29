use super::*;
use crate::{PromiseEvent, PromiseId, PromiseResolution, PromiseStatus, RunModelFacts, RunSource};

fn create(logged: &mut LoggedDrive, number: u64) -> PromiseId {
    let promise_id = PromiseId::from_number(number);
    let promise = crate::Promise {
        promise_id: promise_id.clone(),
        source: crate::PromiseSource::Timer { fire_at_ms: 10 },
        scope: crate::PromiseScope::Session,
        ownership: crate::PromiseOwnership::Model,
        status: PromiseStatus::Pending,
        payload_ref: None,
        error_ref: None,
        deadline_at_ms: None,
        delivered: false,
        notify: true,
        summary: None,
    };
    logged.log.extend(
        commit_core_event_result(
            &mut logged.drive,
            CoreAgentEvent::Promise(PromiseEvent::Created { promise }),
            10,
        )
        .unwrap(),
    );
    promise_id
}

fn resolution(promise_id: PromiseId) -> CoreAgentCommand {
    CoreAgentCommand::ResolvePromise {
        promise_id,
        resolution: PromiseResolution::Resolved {
            payload_ref: Some(BlobRef::from_bytes(b"payload")),
            summary: None,
        },
    }
}

fn started() -> LoggedDrive {
    let mut logged = LoggedDrive::open(config(), &[]);
    let promise_id = create(&mut logged, 1);
    let command = resolution(promise_id.clone());
    let committed = logged.admit(command.clone());
    assert_eq!(committed.len(), 2);
    assert!(matches!(
        committed[0].event,
        CoreAgentEvent::Promise(PromiseEvent::Resolved { .. })
    ));
    assert!(matches!(
        committed[1].event,
        CoreAgentEvent::Run(RunEvent::Accepted(_))
    ));
    assert!(
        crate::admit_command(logged.drive.state(), command, 50)
            .unwrap()
            .is_empty()
    );
    let queued = &logged.drive.state().runs.queued[0];
    assert_eq!(
        queued.submission_id,
        Some(promise_id.followup_submission_id())
    );
    assert_eq!(
        queued.source,
        RunSource::DetachedPromise {
            promise_id,
            status: PromiseStatus::Resolved,
            payload_ref: Some(BlobRef::from_bytes(b"payload")),
            error_ref: None,
        }
    );
    assert!(queued.source.input().is_empty());
    logged.assert_replays(|_| {});
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    let active = logged.drive.state().runs.active.as_ref().unwrap();
    assert!(active.needs_preparation());
    assert_eq!(active.turn_count, 0);
    assert!(matches!(
        logged.drive.next_action(60, 10).unwrap(),
        CoreAgentAction::Idle
    ));
    logged.assert_replays(|_| {});
    logged
}

#[test]
fn preparation_preserves_accepted_identity_and_reconstructs_materialized_input() {
    let mut logged = started();
    let input = user_input(BlobRef::from_bytes(b"materialized"));
    let facts = RunModelFacts {
        input_limit_tokens: Some(8192),
        ..Default::default()
    };
    let run_id = RunId::new(1);
    let prepare = CoreAgentCommand::PrepareRun {
        run_id,
        input: input.clone(),
        model_facts: facts.clone(),
    };
    let prepared = logged.admit(prepare.clone());
    assert_eq!(prepared.len(), 1);
    assert_eq!(prepared[0].joins.run_id, Some(run_id));
    let run = logged.drive.state().runs.active.as_ref().unwrap();
    assert_eq!(run.source.input(), input);
    assert_eq!(run.model_facts, facts);
    assert!(!run.needs_preparation());
    let duplicate = request_run_command(run.submission_id.clone(), input.clone(), run_config());
    assert_eq!(
        rejection_of(
            logged
                .drive
                .admit_command(duplicate.clone(), 60)
                .unwrap_err()
        )
        .kind,
        CommandRejectionKind::DuplicateSubmission
    );
    assert_eq!(
        rejection_of(logged.drive.admit_command(prepare, 60).unwrap_err()).kind,
        CommandRejectionKind::Conflict
    );
    logged.assert_replays(|_| {});
    let request = logged.until_generate();
    logged.resume(final_text_result(&request));
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert_eq!(
        rejection_of(logged.drive.admit_command(duplicate, 60).unwrap_err()).kind,
        CommandRejectionKind::DuplicateSubmission
    );
    let records = logged
        .log
        .iter()
        .filter(|entry| {
            let kind = CoreAgentCodec.encode_event(&entry.event).unwrap().kind;
            crate::event_kind::RUN_RECORD_KINDS.contains(&kind.as_str())
        })
        .cloned()
        .collect::<Vec<_>>();
    let rebuilt = crate::run_record_from_entries(&records).unwrap();
    assert_eq!(rebuilt.source.input(), input);
    assert_eq!(rebuilt, *logged.last_run());
    assert!(
        logged
            .drive
            .state()
            .runs
            .prepared_submission_digest
            .is_none()
    );
    logged.assert_replays(|_| {});
}

/// Logs from before other runs were prepared at their start don't say so on the event.
#[test]
fn an_older_detached_run_still_waits_for_its_input() {
    let logged = started();
    let mut entries = logged
        .log
        .iter()
        .map(|entry| CoreAgentCodec.encode_entry(entry).unwrap())
        .collect::<Vec<_>>();
    for entry in &mut entries {
        if entry.event.kind == crate::event_kind::RUN_ACCEPTED {
            let run = entry.event.payload["run"]["accepted"]
                .as_object_mut()
                .expect("accepted run");
            assert!(run.remove("prepare_at_start").is_some());
        }
    }
    let mut replayed =
        CoreAgentDrive::from_replayed(logged.drive.session_id().clone(), CoreAgentState::new());
    replayed.resume_appended(entries).expect("the log replays");
    assert_eq!(replayed.state(), logged.drive.state());
}

#[test]
fn refused_preparation_leaves_the_run_for_failure_and_the_queue_usable() {
    let mut logged = started();
    let run_id = RunId::new(1);
    for (input, model_facts, kind) in [
        (
            Vec::new(),
            RunModelFacts::default(),
            CommandRejectionKind::Invalid,
        ),
        (
            user_input(BlobRef::from_bytes(b"answer")),
            RunModelFacts {
                input_limit_tokens: Some(0),
                ..Default::default()
            },
            CommandRejectionKind::Invalid,
        ),
        (
            vec![media_input("image/png")],
            RunModelFacts {
                input_types: input_types(&[crate::ModelInputType::Text]),
                ..Default::default()
            },
            CommandRejectionKind::InputTypeUnsupported,
        ),
    ] {
        let command = CoreAgentCommand::PrepareRun {
            run_id,
            input,
            model_facts,
        };
        assert_eq!(
            rejection_of(logged.drive.admit_command(command, 60).unwrap_err()).kind,
            kind
        );
    }
    logged.request_run(b"next");
    logged.admit(CoreAgentCommand::FailRun {
        run_id,
        message_ref: BlobRef::from_bytes(b"refused"),
        kind: crate::RunFailureKind::Internal,
    });
    assert_eq!(logged.last_run().status, RunStatus::Failed);
    assert!(matches!(
        logged.last_run().source,
        RunSource::DetachedPromise { .. }
    ));
    assert_eq!(logged.until_generate().run_id, RunId::new(2));
    logged.assert_replays(|_| {});
}

#[test]
fn cancellation_and_force_close_need_no_preparation() {
    let mut logged = started();
    logged.admit(CoreAgentCommand::CancelRun {
        run_id: RunId::new(1),
        requested_by: None,
    });
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert_eq!(logged.last_run().status, RunStatus::Cancelled);
    let id = create(&mut logged, 2);
    logged.admit(CoreAgentCommand::ResolvePromise {
        promise_id: id,
        resolution: PromiseResolution::Cancelled,
    });
    assert!(logged.drive.state().runs.queued.is_empty());
    let id = create(&mut logged, 3);
    logged.admit(resolution(id));
    create(&mut logged, 4);
    assert_eq!(
        rejection_of(
            logged
                .drive
                .admit_command(CoreAgentCommand::CloseSession { force: false }, 80)
                .unwrap_err()
        )
        .kind,
        CommandRejectionKind::ActiveWork
    );
    logged.admit(CoreAgentCommand::CloseSession { force: true });
    assert!(matches!(logged.pump(), CoreAgentAction::Closed));
    assert_eq!(logged.last_run().status, RunStatus::Cancelled);
    assert_eq!(logged.drive.state().runs.finished.len(), 2);
    logged.assert_replays(|_| {});
}

#[test]
fn only_the_matching_parked_await_consumes_a_detached_result() {
    let (mut logged, batch) = logged_await_dispatch();
    let promise_id = PromiseId::new(WAIT_PROMISE_ID);
    logged.log.extend(
        commit_core_event_result(
            &mut logged.drive,
            CoreAgentEvent::Promise(PromiseEvent::Detached {
                promise_id: promise_id.clone(),
                notify: true,
            }),
            76,
        )
        .unwrap(),
    );
    park_indefinitely(&mut logged, &batch);
    let other = create(&mut logged, 2);
    logged.admit(resolution(other));
    assert_eq!(await_wake(logged.drive.state(), 80), None);
    assert_eq!(logged.admit(resolution(promise_id)).len(), 1);
    assert_eq!(
        await_wake(logged.drive.state(), 80),
        Some(AwaitOutcome::Terminal)
    );
    assert_eq!(logged.drive.state().runs.queued.len(), 1);
    logged.assert_replays(|_| {});
}

#[test]
fn queued_result_survives_pruning_of_the_settled_promise() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.request_run(b"parent");
    let request = logged.until_generate();
    let first = create(&mut logged, 1);
    logged.admit(resolution(first.clone()));
    for n in 2..=crate::MAX_RETAINED_TERMINAL_PROMISES as u64 + 1 {
        let promise_id = create(&mut logged, n);
        logged.admit(CoreAgentCommand::ResolvePromise {
            promise_id,
            resolution: PromiseResolution::Cancelled,
        });
    }
    logged.resume(final_text_result(&request));
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    let state = logged.drive.state();
    assert!(!state.promises.promises.contains_key(&first));
    assert!(matches!(&state.runs.active.as_ref().unwrap().source,
        RunSource::DetachedPromise { promise_id, payload_ref: Some(payload), .. }
        if *promise_id == first && *payload == BlobRef::from_bytes(b"payload")));
    logged.assert_replays(|_| {});
}

#[test]
fn queued_steering_cannot_take_a_detached_followup() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.request_run(b"active");
    let run_id = logged.until_generate().run_id;
    let promise = create(&mut logged, 1);
    logged.admit(resolution(promise));
    let queued_run_id = logged.drive.state().runs.queued[0].run_id;
    let before = logged.drive.state().clone();
    let error = logged
        .drive
        .admit_command(
            CoreAgentCommand::SteerFromQueue {
                run_id,
                queued_run_id,
                requested_by: None,
            },
            60,
        )
        .unwrap_err();
    assert_eq!(rejection_of(error).kind, CommandRejectionKind::Invalid);
    assert_eq!(logged.drive.state(), &before);
    logged.assert_replays(|_| {});
}
