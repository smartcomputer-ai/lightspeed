use super::*;
use crate::{
    CoreAgentStatus, Promise, PromiseResolution, PromiseScope, PromiseSource, PromiseStatus,
    promise_detach_effect, promise_settle_effect,
};

const DEV_SERVER: &str = "npm run dev";

fn process(name: &str) -> PromiseSource {
    PromiseSource::Process {
        environment_id: crate::EnvironmentId::new("env"),
        process_id: format!("cmd-{}", name.replace(' ', "-")),
        command: name.to_owned(),
    }
}

fn call(id: &str, tool: &str) -> ObservedToolCall {
    ObservedToolCall {
        call_id: ToolCallId::new(id),
        target: Some(test_tool_id(tool).into()),
        tool_name: ToolName::new(tool),
        provider_kind: None,
        arguments_ref: BlobRef::from_bytes(b"{}"),
        native_call_ref: None,
    }
}

impl LoggedDrive {
    fn commands() -> Self {
        let mut logged = Self::open(config(), &["exec_command", "detach", "cancel", "await"]);
        logged.request_run(b"start the server");
        logged
    }

    fn calls(&mut self, calls: &[(&str, &str)]) -> ToolInvocationBatchRequest {
        let request = self.until_generate();
        let calls = calls
            .iter()
            .map(|(id, tool)| call(id, tool))
            .collect::<Vec<_>>();
        self.resume(generation_result(
            &request,
            LlmGenerationStatus::Succeeded,
            LlmFinish::ToolCalls,
            calls.iter().map(tool_call_input).collect(),
            calls,
        ));
        self.until_tools()
    }

    fn finish_call(
        &mut self,
        request: &ToolInvocationBatchRequest,
        index: usize,
        status: ToolCallStatus,
        effects: Vec<ToolEffect>,
    ) {
        let mut result = completed_tool_result(request).results.remove(index);
        if status == ToolCallStatus::Failed {
            result = rejected_tool_result(result.call_id, BlobRef::from_bytes(b"failed"));
        }
        result.effects = effects;
        let action = self
            .drive
            .resume_tool_call(request.batch_id, result, 90)
            .expect("resume call");
        self.commit(action);
    }

    /// One call that leaves `name` running.
    fn start(&mut self, name: &str) -> PromiseId {
        let request = self.calls(&[(&name.replace(' ', "-"), "exec_command")]);
        let promise_id = PromiseId::from_number(request.promise_id_base);
        let effect = crate::promise_create_effect(&promise_id, &process(name), None);
        self.finish_call(&request, 0, ToolCallStatus::Succeeded, vec![effect]);
        promise_id
    }

    fn answer(&mut self, text: &[u8]) {
        let request = self.until_generate();
        self.resume(generation_result(
            &request,
            LlmGenerationStatus::Succeeded,
            LlmFinish::Stop,
            vec![message_input(
                ContextMessageRole::Assistant,
                BlobRef::from_bytes(text),
            )],
            Vec::new(),
        ));
    }

    fn settle(&mut self, promise_id: &PromiseId, summary: &str) {
        self.admit(CoreAgentCommand::ResolvePromise {
            promise_id: promise_id.clone(),
            resolution: PromiseResolution::Resolved {
                payload_ref: Some(BlobRef::from_bytes(b"result")),
                summary: Some(summary.to_owned()),
            },
        });
    }

    fn promise(&self, promise_id: &PromiseId) -> &Promise {
        &self.drive.state().promises.promises[promise_id]
    }

    fn notes(&self) -> Vec<String> {
        self.drive
            .state()
            .context
            .entries
            .iter()
            .filter(|entry| crate::is_running_command_note(entry))
            .map(|entry| {
                let text = entry.preview.clone().expect("a note is its own preview");
                assert_eq!(
                    entry.content.content_ref,
                    BlobRef::from_bytes(text.as_bytes())
                );
                text
            })
            .collect()
    }

    fn output(&self) -> Option<BlobRef> {
        self.last_run()
            .output
            .as_ref()
            .map(|output| output.content_ref.clone())
    }

    fn turns_of_the_log(&self) -> usize {
        self.log
            .iter()
            .filter(|entry| matches!(entry.event, CoreAgentEvent::Turn(TurnEvent::Started { .. })))
            .count()
    }
}

#[test]
fn an_answer_with_a_command_still_running_is_followed_by_one_question() {
    let mut logged = LoggedDrive::commands();
    let server = logged.start(DEV_SERVER);
    assert!(matches!(
        logged.promise(&server).source,
        PromiseSource::Process { .. }
    ));
    logged.answer(b"It runs on port 3000.");
    let request = logged.until_generate();
    let question = logged.notes();
    assert_eq!(question.len(), 1);
    assert!(
        question[0].contains("promise_1 `npm run dev`"),
        "{question:?}"
    );
    assert_eq!(
        logged
            .drive
            .state()
            .runs
            .active
            .as_ref()
            .map(|run| run.run_id),
        Some(request.run_id),
        "the run is still going"
    );
    logged.assert_replays(|_| {});

    // The model lets it stop: the first answer stays the output, and the session
    // says what was stopped.
    logged.answer(b"Done.");
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert_eq!(logged.last_run().status, RunStatus::Completed);
    assert_eq!(
        logged.output(),
        Some(BlobRef::from_bytes(b"It runs on port 3000."))
    );
    assert_eq!(logged.promise(&server).status, PromiseStatus::Cancelled);
    let notes = logged.notes();
    assert_eq!(notes.len(), 2);
    assert_eq!(
        notes[1],
        "[Stopped because the run that started it ended: promise_1 `npm run dev`]"
    );
    logged.assert_replays(|_| {});
}

#[test]
fn a_decision_ends_the_run_with_the_answer_it_already_had() {
    let mut logged = LoggedDrive::commands();
    let server = logged.start(DEV_SERVER);
    logged.answer(b"It runs on port 3000.");
    let request = logged.calls(&[("keep", "detach")]);
    let turns = logged.turns_of_the_log();
    logged.finish_call(
        &request,
        0,
        ToolCallStatus::Succeeded,
        vec![promise_detach_effect(&server, false)],
    );
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert_eq!(
        logged.turns_of_the_log(),
        turns,
        "nobody asks the model again"
    );
    assert_eq!(
        logged.output(),
        Some(BlobRef::from_bytes(b"It runs on port 3000."))
    );
    let promise = logged.promise(&server);
    assert_eq!(promise.status, PromiseStatus::Pending);
    assert_eq!(promise.scope, PromiseScope::Session);
    assert!(promise.is_quiet());
    assert_eq!(logged.notes().len(), 1, "nothing was stopped");
    logged.assert_replays(|_| {});

    // A quiet command keeps no session open, starts no run, and ends with the session.
    logged.settle(&server, "finished with exit code 1");
    assert!(logged.drive.state().runs.queued.is_empty());
    logged.request_run(b"again");
    let other = logged.start("npm run other");
    logged.answer(b"ok");
    let request = logged.calls(&[("keep-2", "detach")]);
    logged.finish_call(
        &request,
        0,
        ToolCallStatus::Succeeded,
        vec![promise_detach_effect(&other, false)],
    );
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    logged.admit(CoreAgentCommand::CloseSession { force: false });
    assert_eq!(
        logged.drive.state().lifecycle.status,
        CoreAgentStatus::Closed
    );
    assert_eq!(logged.promise(&other).status, PromiseStatus::Cancelled);
    logged.assert_replays(|_| {});
}

#[test]
fn going_on_after_the_question_makes_the_next_answer_count() {
    let mut logged = LoggedDrive::commands();
    let tests = logged.start("npm test");
    logged.answer(b"The tests are running.");
    let request = logged.calls(&[("read", "exec_command")]);
    logged.finish_call(
        &request,
        0,
        ToolCallStatus::Succeeded,
        vec![promise_settle_effect(
            &tests,
            BlobRef::from_bytes(b"all green"),
            "finished with exit code 0".to_owned(),
        )],
    );
    let promise = logged.promise(&tests);
    assert_eq!(promise.status, PromiseStatus::Resolved);
    assert!(promise.delivered);
    logged.until_generate();
    let notes = logged.notes();
    assert_eq!(notes.len(), 2, "the question and one reminder: {notes:?}");
    assert!(notes[1].contains("give your whole answer again"));
    let request = logged.calls(&[("look", "exec_command")]);
    logged.finish_call(&request, 0, ToolCallStatus::Succeeded, Vec::new());
    logged.answer(b"The tests are running. All of them pass.");
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert_eq!(
        logged.output(),
        Some(BlobRef::from_bytes(
            b"The tests are running. All of them pass."
        ))
    );
    assert_eq!(logged.notes().len(), 2, "no turn is reminded again");
    logged.assert_replays(|_| {});
}

#[test]
fn a_failed_decision_gets_another_turn_and_steering_a_new_answer() {
    let mut logged = LoggedDrive::commands();
    logged.start(DEV_SERVER);
    logged.answer(b"first");
    let request = logged.calls(&[("keep", "detach")]);
    logged.finish_call(&request, 0, ToolCallStatus::Failed, Vec::new());
    let request = logged.until_generate();
    logged.steer(request.run_id, b"and the port?");
    logged.answer(b"noted");
    logged.answer(b"3000");
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert_eq!(logged.output(), Some(BlobRef::from_bytes(b"3000")));
    assert_eq!(
        logged.notes().len(),
        2,
        "one question, and one note about what was stopped"
    );
    logged.assert_replays(|_| {});
}

#[test]
fn without_a_turn_left_the_run_ends_and_only_notes_what_it_stopped() {
    let mut logged = LoggedDrive::open(config(), &["exec_command"]).with_turn_limit(2);
    logged.request_run(b"start");
    let server = logged.start(DEV_SERVER);
    logged.answer(b"running");
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert_eq!(logged.last_run().status, RunStatus::Completed);
    assert_eq!(logged.promise(&server).status, PromiseStatus::Cancelled);
    assert_eq!(logged.notes().len(), 1);
    logged.assert_replays(|_| {});
}

/// The question costs a turn that the model didn't ask for. If that turn fails, the
/// run has still given its answer.
#[test]
fn an_answer_stands_when_the_turn_after_the_question_fails() {
    let fail = |logged: &mut LoggedDrive| {
        let request = logged.until_generate();
        let mut failed = generation_result(
            &request,
            LlmGenerationStatus::Failed,
            LlmFinish::Failed,
            Vec::new(),
            Vec::new(),
        );
        failed.failure_ref = Some(BlobRef::from_bytes(b"the provider is down"));
        logged.resume(failed);
        assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    };

    let mut logged = LoggedDrive::commands();
    let server = logged.start(DEV_SERVER);
    logged.answer(b"It runs on port 3000.");
    fail(&mut logged);
    assert_eq!(logged.last_run().status, RunStatus::Completed);
    assert_eq!(
        logged.output(),
        Some(BlobRef::from_bytes(b"It runs on port 3000."))
    );
    assert_eq!(logged.promise(&server).status, PromiseStatus::Cancelled);
    logged.assert_replays(|_| {});

    // What the model or the user took up again after the answer can fail as usual.
    let mut logged = LoggedDrive::commands();
    logged.start(DEV_SERVER);
    logged.answer(b"It runs on port 3000.");
    let request = logged.calls(&[("read", "exec_command")]);
    logged.finish_call(&request, 0, ToolCallStatus::Succeeded, Vec::new());
    fail(&mut logged);
    assert_eq!(logged.last_run().status, RunStatus::Failed);

    let mut logged = LoggedDrive::commands();
    logged.start(DEV_SERVER);
    logged.answer(b"It runs on port 3000.");
    let request = logged.until_generate();
    logged.steer(request.run_id, b"use port 4000");
    logged.answer(b"noted");
    fail(&mut logged);
    assert_eq!(logged.last_run().status, RunStatus::Failed);
    logged.assert_replays(|_| {});
}

#[test]
fn an_answer_stands_when_the_question_uses_up_the_last_turn() {
    let mut logged = LoggedDrive::open(config(), &["exec_command", "await"]).with_turn_limit(3);
    logged.request_run(b"start");
    logged.start(DEV_SERVER);
    logged.answer(b"running");
    let request = logged.calls(&[("look", "exec_command")]);
    logged.finish_call(&request, 0, ToolCallStatus::Succeeded, Vec::new());
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert_eq!(logged.last_run().status, RunStatus::Completed);
    assert_eq!(logged.output(), Some(BlobRef::from_bytes(b"running")));
    logged.assert_replays(|_| {});
}

#[test]
fn every_attempt_of_a_start_means_the_same_command() {
    let mut logged = LoggedDrive::open(config(), &["exec_command"]);
    logged.request_run(b"start");
    let mut request = logged.calls(&[("one", "exec_command"), ("two", "exec_command")]);
    assert_eq!(request.started_command(0), None, "another tool");
    for call in &mut request.calls {
        call.tool_id = Some(ToolId::new(crate::RUN_PROCESS_TOOL_ID));
    }
    assert_eq!(request.started_command(0), None, "no machine to run it on");
    request.environment = Some(crate::SessionEnvironment {
        environment_id: "env".to_owned(),
        directory: None,
    });
    let first = request.started_command(0).expect("a command");
    assert_eq!(first.environment_id.as_str(), "env");
    assert_eq!(first.process_id.len(), "cmd-".len() + 32);
    assert_eq!(request.started_command(0), Some(first.clone()));
    assert_ne!(request.started_command(1), Some(first.clone()));
    // Providers use a call id again in another turn.
    request.turn_id = TurnId::new(99);
    assert_ne!(request.started_command(0), Some(first));
}

#[test]
fn a_command_that_finishes_meanwhile_is_noted_once_before_the_next_turn() {
    let mut logged = LoggedDrive::commands();
    let tests = logged.start("npm test");
    let lint = logged.start("npm run lint");
    logged.settle(&tests, "finished with exit code 1");
    let request = logged.until_generate();
    assert_eq!(
        logged.notes(),
        ["[`npm test` finished with exit code 1. Await promise_1 for its result.]"]
    );
    assert!(logged.promise(&tests).delivered);
    logged.assert_replays(|_| {});
    // Settling between two turns never starts one.
    logged.resume(generation_result(
        &request,
        LlmGenerationStatus::Succeeded,
        LlmFinish::Stop,
        Vec::new(),
        Vec::new(),
    ));
    logged.settle(&lint, "finished with exit code 0");
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert_eq!(logged.notes().len(), 1);
    assert_eq!(logged.last_run().status, RunStatus::Completed);
}

#[test]
fn an_awaited_result_is_delivered_by_the_await_only() {
    let mut logged = LoggedDrive::commands();
    let first = logged.start("npm test");
    let second = logged.start("npm run lint");
    let request = logged.calls(&[("wait", "await")]);
    let park = logged
        .drive
        .park_tool_batch(
            request.batch_id,
            ToolCallId::new("wait"),
            Vec::new(),
            AwaitSpec {
                promise_ids: vec![first.clone(), second.clone()],
                mode: AwaitMode::Any,
                deadline_at_ms: None,
            },
            95,
        )
        .expect("park");
    logged.commit(park);
    logged.settle(&first, "finished with exit code 0");
    // This one ends after the results were read, so the model has not seen it.
    logged.settle(&second, "finished with exit code 2");
    let visible = BlobRef::from_bytes(b"text of the result");
    logged.admit(CoreAgentCommand::UnparkToolBatch(UnparkToolBatchCommand {
        run_id: request.run_id,
        batch_id: request.batch_id,
        claim: AwaitOutcome::Terminal,
        claim_observed_at_ms: 50,
        output: ToolBatchUnparkOutput::AwaitTool {
            result_ref: BlobRef::from_bytes(b"{}"),
            visible_ref: Some(visible.clone()),
            additional_context: Vec::new(),
            attachments: Vec::new(),
            delivered: vec![first.clone()],
        },
    }));
    assert!(logged.promise(&first).delivered);
    logged.until_generate();
    assert_eq!(
        logged.notes(),
        ["[`npm run lint` finished with exit code 2. Await promise_2 for its result.]"]
    );
    let shown = logged.drive.state().context.entries.iter().any(|entry| {
        matches!(entry.kind, ContextEntryKind::ToolResult { .. })
            && entry.content.content_ref == visible
    });
    assert!(
        shown,
        "the model reads the text, not the structured results"
    );
    logged.assert_replays(|_| {});
}

#[test]
fn a_detached_command_with_a_follow_up_still_starts_a_run() {
    let mut logged = LoggedDrive::commands();
    let build = logged.start("npm run build");
    let request = logged.calls(&[("later", "detach")]);
    logged.finish_call(
        &request,
        0,
        ToolCallStatus::Succeeded,
        vec![promise_detach_effect(&build, true)],
    );
    logged.answer(b"I will report.");
    assert!(matches!(logged.pump(), CoreAgentAction::Idle));
    assert!(
        logged.notes().is_empty(),
        "a detached command is no question"
    );
    logged.settle(&build, "finished with exit code 0");
    assert_eq!(logged.drive.state().runs.queued.len(), 1);
    logged.assert_replays(|_| {});
}

#[test]
fn a_result_seen_by_a_call_settles_even_when_the_watcher_was_first() {
    let mut logged = LoggedDrive::commands();
    let tests = logged.start("npm test");
    let request = logged.calls(&[("poll", "exec_command")]);
    logged.settle(&tests, "finished with exit code 0");
    logged.finish_call(
        &request,
        0,
        ToolCallStatus::Succeeded,
        vec![promise_settle_effect(
            &tests,
            BlobRef::from_bytes(b"the same end"),
            "finished with exit code 0".to_owned(),
        )],
    );
    let promise = logged.promise(&tests);
    assert_eq!(promise.payload_ref, Some(BlobRef::from_bytes(b"result")));
    assert!(promise.delivered);
    logged.until_generate();
    assert!(logged.notes().is_empty());
    logged.assert_replays(|_| {});
}

#[test]
fn the_texts_of_an_append_are_found_in_its_events() {
    let mut logged = LoggedDrive::commands();
    logged.start(DEV_SERVER);
    logged.answer(b"running");
    let CoreAgentAction::AppendEvents { events, .. } = logged.drive.next_action(60, 64).unwrap()
    else {
        panic!("the question is appended")
    };
    let texts = crate::harness_written_texts(&events);
    assert_eq!(texts.len(), 1);
    assert!(texts[0].starts_with("[You have given your answer."));
    assert!(logged.log.iter().all(|entry| {
        let event = CoreAgentCodec.encode_uncommitted(&crate::UncommittedCoreAgentEvent {
            observed_at_ms: 1,
            joins: entry.joins.clone(),
            event: entry.event.clone(),
        });
        crate::harness_written_texts(&[event.unwrap()]).is_empty()
    }));
}

fn stretch(
    logged: &mut LoggedDrive,
    step: CoreAgentAction,
    hold: impl Fn(&CoreAgentState, &[UncommittedStoredEvent]) -> bool,
) -> Vec<String> {
    let step = logged.drive.follow_up(step, 60, hold).expect("follow up");
    logged
        .commit_ahead(step)
        .iter()
        .map(|entry| CoreAgentCodec.encode_event(&entry.event).unwrap().kind)
        .map(|kind| kind.trim_start_matches("lightspeed.core.").to_owned())
        .collect()
}

impl LoggedDrive {
    /// Store an append the drive has already run ahead of.
    fn commit_ahead(&mut self, action: CoreAgentAction) -> Vec<CoreAgentEntry> {
        let CoreAgentAction::AppendEvents {
            expected_head,
            events,
        } = action
        else {
            panic!("expected append action");
        };
        let head = expected_head.map_or(0, |position| position.seq.as_u64());
        let entries = events
            .into_iter()
            .enumerate()
            .map(|(index, event)| StoredSessionEntry {
                position: SessionPosition {
                    seq: EventSeq::new(head + index as u64 + 1),
                },
                observed_at_ms: event.observed_at_ms,
                joins: event.joins,
                event: event.event,
            })
            .collect();
        let entries = self.drive.resume_appended(entries).expect("resume");
        self.log.extend(entries.clone());
        entries
    }
}

#[test]
fn a_command_is_stored_in_two_appends_one_before_it_runs_and_one_before_the_next_request() {
    let mut logged = LoggedDrive::commands();
    let request = logged.until_generate();
    let calls = vec![call("one", "exec_command")];
    let answer = logged
        .drive
        .resume_generation(
            generation_result(
                &request,
                LlmGenerationStatus::Succeeded,
                LlmFinish::ToolCalls,
                calls.iter().map(tool_call_input).collect(),
                calls,
            ),
            70,
        )
        .unwrap();
    assert_eq!(
        stretch(&mut logged, answer, |_, _| false),
        [
            "context.entries_applied",
            "turn.generation_completed",
            "turn.completed",
            "tool.batch_started",
            "tool.call_started",
        ]
    );
    let CoreAgentAction::InvokeTools { request } = logged.drive.next_action_unbounded(80).unwrap()
    else {
        panic!("the call is next")
    };
    let result = completed_tool_result(&request).results.remove(0);
    let done = logged
        .drive
        .resume_tool_call(request.batch_id, result, 90)
        .unwrap();
    assert_eq!(
        stretch(&mut logged, done, |_, _| false),
        [
            "tool.call_completed",
            "context.entries_applied",
            "tool.batch_completed",
            "turn.started",
            "turn.planned",
            "turn.generation_requested",
        ]
    );
    assert!(matches!(
        logged.drive.next_action_unbounded(100).unwrap(),
        CoreAgentAction::GenerateLlm { .. }
    ));
    logged.assert_replays(|_| {});
}

#[test]
fn the_host_can_end_a_stretch_before_any_step() {
    let mut logged = LoggedDrive::commands();
    let request = logged.calls(&[("one", "exec_command")]);
    let result = completed_tool_result(&request).results.remove(0);
    let done = logged
        .drive
        .resume_tool_call(request.batch_id, result, 90)
        .unwrap();
    let kinds = stretch(&mut logged, done, |_, next| {
        next.iter()
            .any(|event| event.event.kind == crate::event_kind::TURN_STARTED)
    });
    assert_eq!(
        kinds.last().map(String::as_str),
        Some("tool.batch_completed")
    );
    logged.steer(request.run_id, b"wait");
    logged.until_generate();
    let steering = logged.log.iter().any(|entry| {
        matches!(&entry.event, CoreAgentEvent::Context(ContextEvent::EntriesApplied { entries, .. })
            if matches!(entries[0].source, ContextEntrySource::Steering { .. }))
    });
    assert!(steering, "what came in between is part of the next request");
    logged.assert_replays(|_| {});
}

#[test]
fn a_drive_that_ran_ahead_accepts_only_its_own_events() {
    let mut logged = LoggedDrive::commands();
    let first = logged.drive.next_action_unbounded(60).unwrap();
    let step = logged.drive.follow_up(first, 60, |_, _| false).unwrap();
    let CoreAgentAction::AppendEvents { events, .. } = step else {
        panic!("expected append action");
    };
    assert!(events.len() > 1);
    let short = events
        .into_iter()
        .take(1)
        .map(|event| StoredSessionEntry {
            position: SessionPosition {
                seq: EventSeq::new(99),
            },
            observed_at_ms: event.observed_at_ms,
            joins: event.joins,
            event: event.event,
        })
        .collect();
    assert!(matches!(
        logged.drive.resume_appended(short),
        Err(CoreAgentDriveError::Domain(_))
    ));
}
