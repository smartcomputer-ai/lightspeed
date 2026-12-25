use super::*;
use crate::{Attribution, SubmissionId, queued_steering_submission_id};

fn convert(run_id: RunId, queued_run_id: RunId) -> CoreAgentCommand {
    CoreAgentCommand::SteerFromQueue {
        run_id,
        queued_run_id,
        requested_by: Some(Attribution::Local),
    }
}

fn rejected(logged: &mut LoggedDrive, command: CoreAgentCommand, kind: CommandRejectionKind) {
    let before = logged.drive.state().clone();
    let error = logged.drive.admit_command(command, 90).unwrap_err();
    assert_eq!(rejection_of(error).kind, kind);
    assert_eq!(logged.drive.state(), &before);
}

#[test]
fn conversion_interrupts_a_parked_await_once_and_replays() {
    let (mut logged, batch) = logged_await_dispatch();
    park_indefinitely(&mut logged, &batch);
    logged.request_run(b"earlier");
    let mut input = user_input(BlobRef::from_bytes(b"steer"));
    input[0].origin = Some("user:operator".into());
    input[0].preview = Some("original".into());
    input[0].provenance_ref = Some(BlobRef::from_bytes(b"source"));
    input.push(media_input("image/png"));
    let original = SubmissionId::new("queued-message");
    logged.admit(request_run_command(
        Some(original.clone()),
        input.clone(),
        run_config(),
    ));
    logged.request_run(b"later");
    let queue = &logged.drive.state().runs.queued;
    let [first, selected, last] = queue.as_slice() else {
        panic!("expected three queued runs")
    };
    let remaining = [first.clone(), last.clone()];
    let queued = selected.run_id;
    assert_eq!(await_wake(logged.drive.state(), u64::MAX), None);
    let command = convert(batch.run_id, queued);
    let entries = logged.admit(command.clone());
    let [cancelled, accepted] = entries.as_slice() else {
        panic!("expected a single two-event append")
    };
    assert_eq!(cancelled.joins.run_id, Some(queued));
    assert_eq!(cancelled.joins.submission_id, None);
    assert_eq!(
        cancelled.event,
        CoreAgentEvent::Run(RunEvent::QueuedCancelled {
            run_id: queued,
            requested_by: Some(Attribution::Local)
        })
    );
    let receipt = queued_steering_submission_id(queued);
    assert_eq!(accepted.joins.run_id, Some(batch.run_id));
    assert_eq!(accepted.joins.submission_id.as_ref(), Some(&receipt));
    assert!(
        matches!(&accepted.event, CoreAgentEvent::Run(RunEvent::SteeringAccepted {
        run_id, submission_id, input: stored, requested_by: Some(Attribution::Local), ..
    }) if *run_id == batch.run_id && submission_id == &receipt && stored == &input)
    );
    assert_eq!(logged.drive.state().runs.queued, remaining);
    assert_eq!(logged.last_run().status, RunStatus::Cancelled);
    assert_eq!(logged.last_run().submission_id.as_ref(), Some(&original));
    assert_eq!(
        await_wake(logged.drive.state(), 91),
        Some(AwaitOutcome::Interrupted)
    );
    logged.assert_replays(|_| {});
    assert!(matches!(
        logged.drive.admit_command(command, 92).unwrap(),
        CoreAgentAction::Idle
    ));
    rejected(
        &mut logged,
        convert(remaining[0].run_id, queued),
        CommandRejectionKind::DuplicateSubmission,
    );
    let unpark = unpark_tool_batch_command_with_claim(&batch, AwaitOutcome::Interrupted);
    let action = logged.drive.admit_command(unpark, 93).expect("unpark");
    logged.commit(action);
    let next = logged.until_generate();
    assert_eq!(next.run_id, batch.run_id);
    let carried = next
        .request
        .context
        .entries
        .iter()
        .filter(|entry| matches!(entry.source, ContextEntrySource::Steering { .. }))
        .map(|entry| entry.content.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        carried,
        input
            .into_iter()
            .map(|entry| entry.content)
            .collect::<Vec<_>>()
    );
    logged.assert_replays(|_| {});
}

#[test]
fn finishing_first_never_retargets_steering_to_the_successor() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.request_run(b"active");
    let first = logged.until_generate();
    logged.request_run(b"next");
    logged.request_run(b"later");
    let next = logged.drive.state().runs.queued[0].run_id;
    let later = logged.drive.state().runs.queued[1].run_id;
    logged.resume(final_turn(&first));
    let second = logged.until_generate();
    assert_eq!(second.run_id, next);
    for queued in [next, later] {
        rejected(
            &mut logged,
            convert(first.run_id, queued),
            CommandRejectionKind::UnknownReference,
        );
    }
    logged.admit(convert(next, later));
    logged.assert_replays(|_| {});
    logged.resume(final_turn(&second));
    let extended = logged.until_generate();
    assert_eq!(extended.run_id, next);
    assert_eq!(steering_entries_in(&extended.request.context.entries), 1);
    logged.assert_replays(|_| {});
}

#[test]
fn stale_source_target_or_cancelling_target_never_dequeues_input() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.request_run(b"active");
    let active = logged.until_generate().run_id;
    logged.request_run(b"queued");
    let queued = logged.drive.state().runs.queued[0].run_id;
    rejected(
        &mut logged,
        convert(RunId::new(999), queued),
        CommandRejectionKind::UnknownReference,
    );
    rejected(
        &mut logged,
        convert(active, RunId::new(999)),
        CommandRejectionKind::UnknownReference,
    );
    logged.admit(CoreAgentCommand::CancelRun {
        run_id: active,
        requested_by: None,
    });
    rejected(
        &mut logged,
        convert(active, queued),
        CommandRejectionKind::ActiveWork,
    );
    logged.assert_replays(|_| {});
}

#[test]
fn incompatible_media_stays_queued() {
    let mut logged = LoggedDrive::open(completions_config(), &[]);
    logged.admit(run_with_facts(
        user_input(BlobRef::from_bytes(b"input")),
        crate::RunModelFacts {
            input_types: input_types(&[crate::ModelInputType::Text]),
            ..Default::default()
        },
    ));
    let active = logged.until_generate().run_id;
    logged.admit(request_run_command(
        None,
        vec![media_input("image/png")],
        run_config(),
    ));
    let queued = logged.drive.state().runs.queued[0].run_id;
    rejected(
        &mut logged,
        convert(active, queued),
        CommandRejectionKind::InputTypeUnsupported,
    );
    logged.assert_replays(|_| {});
}

#[test]
fn protected_deliveries_cannot_be_converted() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.request_run(b"active");
    let active = logged.until_generate().run_id;
    let CoreAgentCommand::RequestRun(base) = request_run_command(
        None,
        user_input(BlobRef::from_bytes(b"protected")),
        run_config(),
    ) else {
        unreachable!()
    };
    let mut internal = base.clone();
    internal.submission_id = Some(SubmissionId::new("bot-event-v1-delivery"));
    let mut notify = base.clone();
    notify
        .notify_on_terminal
        .push(crate::RunTerminalNotifyIntent {
            holder_workflow_id: "holder".into(),
            token: "promise_1".into(),
        });
    let mut answer = base.clone();
    answer.submission_id = Some(SubmissionId::new("answer-interaction_1"));
    let mut opaque = base;
    opaque.source = RunRequestSource::Input {
        input: vec![provider_opaque_input(BlobRef::from_bytes(b"opaque"))],
    };
    for request in [internal, notify, answer, opaque] {
        logged.admit(CoreAgentCommand::RequestRun(request));
        let queued = logged.drive.state().runs.queued.last().unwrap().run_id;
        rejected(
            &mut logged,
            convert(active, queued),
            CommandRejectionKind::Invalid,
        );
    }
    logged.assert_replays(|_| {});
}

#[test]
fn ordinary_requests_cannot_claim_a_conversion_receipt() {
    let mut logged = LoggedDrive::open(config(), &[]);
    logged.request_run(b"active");
    let run_id = logged.until_generate().run_id;
    let id = queued_steering_submission_id(RunId::new(42));
    assert_eq!(id.as_str(), "internal:queued-steer:run_42");
    let input = user_input(BlobRef::from_bytes(b"spoof"));
    rejected(
        &mut logged,
        request_run_command(Some(id.clone()), input.clone(), run_config()),
        CommandRejectionKind::Invalid,
    );
    rejected(
        &mut logged,
        CoreAgentCommand::RequestRunSteering {
            run_id,
            submission_id: id,
            input,
            requested_by: None,
        },
        CommandRejectionKind::Invalid,
    );
}
