//! What a run owes the model about commands that outlive their call.
//!
//! A run owns its commands: they end with it unless they are detached. Nothing of
//! that happens silently. A command that finishes while the model does something else
//! is noted before the next turn; an answer given while commands still run is followed
//! by one question about them; and what a run stopped is written down for the next.
//!
//! The harness writes these texts itself, from facts in its state. They are ordinary
//! user-role entries whose preview is their whole content, which
//! [`harness_written_texts`] hands to whoever stores the append.

use crate::{
    ActiveRun, BlobRef, ContentRef, ContextEntry, ContextEntryInput, ContextEntryKind,
    ContextEntrySource, ContextEvent, ContextMessageRole, CoreAgentCodec, CoreAgentEvent,
    CoreAgentEventProposal, CoreAgentJoins, CoreAgentState, DomainError, Promise, PromiseEvent,
    PromiseId, PromiseSource, RunFailureKind, RunId, RunStatus, ToolCallStatus, ToolId, TurnId,
    TurnOutcome, TurnStatus, core::components::context::context_entries_from_inputs,
    session::UncommittedStoredEvent,
};
use serde::{Deserialize, Serialize};

/// The source label and origin of the entries this module writes.
pub const RUNNING_COMMAND_NOTE_SOURCE: &str = "running_commands";
pub const RUNNING_COMMAND_NOTE_ORIGIN: &str = "runtime.running_commands";

/// Begins the question about running commands.
const QUESTION_START: &str = "[You have given your answer.";

/// For a model that goes on working after the question. Otherwise it only adds what is
/// new, and whoever reads the output of the run would miss everything before.
const ANSWER_AGAIN: &str = "[Once you are done, give your whole answer again, together with \
     what is new. It replaces the one you gave before.]";

/// Commands a note names one by one. The rest is only counted.
const MAX_NAMED_COMMANDS: usize = 16;

/// The run gave its answer while commands were still running, and the model was asked
/// about them. This happens once in a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningCommandsQuestion {
    /// The turn that gave the answer.
    pub turn_id: TurnId,
    /// The answer. It stays the run's output unless the model goes on working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<ContentRef>,
    /// The model did more than decide about the commands, or somebody steered the
    /// run, so its next answer is the one that counts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continued: bool,
    /// Somebody steered the run, so the answer it gave is not the last word.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steered: bool,
}

/// Tools that only decide about work which is already running.
fn only_decides(tool_id: Option<&ToolId>) -> bool {
    tool_id.is_some_and(|id| {
        matches!(
            id.as_str(),
            crate::core::drive::DETACH_TOOL_ID | crate::core::drive::CANCEL_TOOL_ID
        )
    })
}

/// Commands that end with `run_id`.
pub(crate) fn commands_owned_by(
    state: &CoreAgentState,
    run_id: RunId,
) -> impl Iterator<Item = &Promise> {
    state
        .promises
        .pending_for_run(run_id)
        .filter(|promise| promise.source.is_process())
}

/// Ended commands a call can still ask about; older ones read as unknown.
const MAX_ENDED_SESSION_COMMANDS: usize = 64;

/// What a call that names a command by its promise may refer to: every running one
/// and the ones that ended last.
pub(crate) fn session_commands(state: &CoreAgentState) -> Vec<crate::SessionCommand> {
    let command = |promise: &Promise| match &promise.source {
        PromiseSource::Process {
            environment_id,
            process_id,
            command,
        } => Some(crate::SessionCommand {
            promise_id: promise.promise_id.clone(),
            environment_id: environment_id.clone(),
            process_id: process_id.clone(),
            command: command.clone(),
            status: promise.status,
            payload_ref: promise.payload_ref.clone(),
            error_ref: promise.error_ref.clone(),
            summary: promise.summary.clone(),
        }),
        PromiseSource::Timer { .. } | PromiseSource::Workflow { .. } => None,
    };
    let ended = state
        .promises
        .settled
        .iter()
        .rev()
        .filter_map(|promise_id| state.promises.promises.get(promise_id))
        .filter_map(command)
        .take(MAX_ENDED_SESSION_COMMANDS);
    state
        .promises
        .pending()
        .filter_map(command)
        .chain(ended)
        .collect()
}

/// A turn of this run queued calls. Anything but a decision about the running
/// commands means the model went on working.
pub(crate) fn note_queued_calls(active_run: &mut ActiveRun, turn_id: TurnId) {
    let went_on = active_run
        .turns
        .get(&turn_id)
        .and_then(|turn| turn.facts.as_ref())
        .is_some_and(|facts| {
            facts
                .tool_calls
                .iter()
                .any(|call| !only_decides(call.tool_id()))
        });
    if went_on && let Some(question) = active_run.running_commands_question.as_mut() {
        question.continued = true;
    }
}

/// The question has been written and no turn has carried it yet.
pub(crate) fn question_is_unanswered(active_run: &ActiveRun, latest_turn: TurnId) -> bool {
    active_run
        .running_commands_question
        .as_ref()
        .is_some_and(|question| question.turn_id == latest_turn)
}

/// The run's output when its latest turn answered with `output`.
pub(crate) fn run_output(active_run: &ActiveRun, output: Option<ContentRef>) -> Option<ContentRef> {
    match active_run.running_commands_question.as_ref() {
        Some(question) if !question.continued => question.answer.clone().or(output),
        _ => output,
    }
}

/// What a run ends with when it cannot go on after the question. The question is ours
/// and costs a turn, so neither may turn a run that has given its answer into a failed
/// one. Work that the model took up again and could not finish is a failure of its own.
pub(crate) fn standing_answer<'a>(
    active_run: &'a ActiveRun,
    failure: &RunFailureKind,
) -> Option<&'a RunningCommandsQuestion> {
    active_run
        .running_commands_question
        .as_ref()
        .filter(|question| {
            !question.steered && (!question.continued || *failure == RunFailureKind::LimitExceeded)
        })
}

/// The model answered the question with nothing but decisions, and all of them were
/// carried out. The run is over with the answer it already had, without asking the
/// model for another one.
pub(crate) fn question_is_settled(active_run: &ActiveRun, latest_turn: TurnId) -> bool {
    active_run
        .running_commands_question
        .as_ref()
        .is_some_and(|question| !question.continued && question.turn_id != latest_turn)
        && !crate::core::components::run::has_unconsumed_steering(active_run)
        && active_run
            .completed_tool_batches
            .values()
            .next_back()
            .is_some_and(|batch| {
                batch.turn_id == latest_turn
                    && batch
                        .results
                        .iter()
                        .all(|result| result.status == ToolCallStatus::Succeeded)
            })
}

/// The answer is there and commands still run: ask about them before the run ends.
/// Without a turn left there is nobody to ask, and the note about what was stopped
/// has to do.
pub(crate) fn question_proposals(
    state: &CoreAgentState,
    active_run: &ActiveRun,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    if active_run.status != RunStatus::Running
        || active_run.running_commands_question.is_some()
        || crate::core::components::run::has_unconsumed_steering(active_run)
        || crate::core::components::run::turn_limit_reached(active_run)
    {
        return Ok(Vec::new());
    }
    let Some((turn_id, turn)) = active_run.turns.iter().next_back() else {
        return Ok(Vec::new());
    };
    if turn.status != TurnStatus::Completed
        || !matches!(turn.outcome, Some(TurnOutcome::FinalOutput { .. }))
    {
        return Ok(Vec::new());
    }
    let running = commands_owned_by(state, active_run.run_id).collect::<Vec<_>>();
    if running.is_empty() {
        return Ok(Vec::new());
    }
    let joins = CoreAgentJoins {
        run_id: Some(active_run.run_id),
        turn_id: Some(*turn_id),
        ..CoreAgentJoins::default()
    };
    Ok(vec![
        CoreAgentEventProposal::new(
            joins.clone(),
            CoreAgentEvent::Run(crate::RunEvent::RunningCommandsRaised {
                run_id: active_run.run_id,
                promise_ids: running
                    .iter()
                    .map(|promise| promise.promise_id.clone())
                    .collect(),
            }),
        ),
        note_proposal(state, joins, question_text(&running))?,
    ])
}

/// The model went on working after the question: remind it once, right before its next
/// turn, that its next answer has to be complete. Steering asks for something new.
pub(crate) fn answer_again_proposals(
    state: &CoreAgentState,
    active_run: &ActiveRun,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    let went_on = active_run
        .running_commands_question
        .as_ref()
        .is_some_and(|question| question.continued && !question.steered);
    let last_word = state
        .context
        .entries
        .iter()
        .rev()
        .filter(|entry| is_running_command_note(entry))
        .filter_map(|entry| entry.preview.as_deref())
        .find(|text| *text == ANSWER_AGAIN || text.starts_with(QUESTION_START));
    if !went_on || last_word.is_none_or(|text| text == ANSWER_AGAIN) {
        return Ok(Vec::new());
    }
    let joins = CoreAgentJoins {
        run_id: Some(active_run.run_id),
        ..CoreAgentJoins::default()
    };
    Ok(vec![note_proposal(state, joins, ANSWER_AGAIN.to_owned())?])
}

/// Commands of this run that ended without the model having seen it, noted right
/// before its next turn. This never causes a turn of its own.
pub(crate) fn finished_proposals(
    state: &CoreAgentState,
    active_run: &ActiveRun,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    let finished = state
        .promises
        .promises
        .values()
        .filter(|promise| {
            promise.source.is_process()
                && !promise.delivered
                && promise.scope
                    == crate::PromiseScope::Run {
                        run_id: active_run.run_id,
                    }
                && matches!(
                    promise.status,
                    crate::PromiseStatus::Resolved | crate::PromiseStatus::Failed
                )
        })
        .collect::<Vec<_>>();
    if finished.is_empty() {
        return Ok(Vec::new());
    }
    let joins = CoreAgentJoins {
        run_id: Some(active_run.run_id),
        ..CoreAgentJoins::default()
    };
    let text = finished
        .iter()
        .map(|promise| {
            format!(
                "`{}` {}. Await {} for its result.",
                command_of(promise),
                promise.summary.as_deref().unwrap_or("ended"),
                promise.promise_id
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(vec![
        note_proposal(state, joins.clone(), format!("[{text}]"))?,
        delivered_proposal(
            joins,
            finished
                .iter()
                .map(|promise| promise.promise_id.clone())
                .collect(),
        ),
    ])
}

/// What a run stopped by ending. `state` is the state that end leaves behind.
pub(crate) fn stopped_proposal(
    state: &CoreAgentState,
    run_id: RunId,
    stopped: &[Promise],
) -> Result<CoreAgentEventProposal, DomainError> {
    let stopped = stopped.iter().collect::<Vec<_>>();
    note_proposal(
        state,
        CoreAgentJoins {
            run_id: Some(run_id),
            ..CoreAgentJoins::default()
        },
        format!(
            "[Stopped because the run that started {} ended: {}]",
            if stopped.len() == 1 { "it" } else { "them" },
            listing(&stopped)
        ),
    )
}

/// The promises among `promise_ids` whose end the model now knows for the first time.
pub(crate) fn newly_delivered(state: &CoreAgentState, promise_ids: &[PromiseId]) -> Vec<PromiseId> {
    promise_ids
        .iter()
        .filter(|promise_id| {
            state
                .promises
                .promises
                .get(*promise_id)
                .is_some_and(|promise| {
                    promise.source.is_process()
                        && promise.status.is_terminal()
                        && !promise.delivered
                })
        })
        .cloned()
        .collect()
}

pub(crate) fn delivered_proposal(
    joins: CoreAgentJoins,
    promise_ids: Vec<PromiseId>,
) -> CoreAgentEventProposal {
    CoreAgentEventProposal::new(
        joins,
        CoreAgentEvent::Promise(PromiseEvent::Delivered { promise_ids }),
    )
}

fn question_text(running: &[&Promise]) -> String {
    let (these, them, one) = if running.len() == 1 {
        ("This command is", "it", "it")
    } else {
        ("These commands are", "them", "one of them")
    };
    format!(
        "{QUESTION_START} {these} still running and will be stopped now, because the run that started {them} ends: {}.\n\
         - To keep {one} running, such as a server that is needed later: call detach with its promise and notify: false.\n\
         - To be called again when {one} ends: call detach with its promise.\n\
         - If you still need a result now: await it, and then answer again.\n\
         - Otherwise reply briefly that you are done. Don't repeat your answer: it stands.]",
        listing(running)
    )
}

fn listing(promises: &[&Promise]) -> String {
    let mut text = promises
        .iter()
        .take(MAX_NAMED_COMMANDS)
        .map(|promise| format!("{} `{}`", promise.promise_id, command_of(promise)))
        .collect::<Vec<_>>()
        .join(", ");
    if promises.len() > MAX_NAMED_COMMANDS {
        text.push_str(&format!(
            ", and {} more",
            promises.len() - MAX_NAMED_COMMANDS
        ));
    }
    text
}

fn command_of(promise: &Promise) -> &str {
    match &promise.source {
        PromiseSource::Process { command, .. } => command,
        PromiseSource::Timer { .. } | PromiseSource::Workflow { .. } => "",
    }
}

fn note_proposal(
    state: &CoreAgentState,
    joins: CoreAgentJoins,
    text: String,
) -> Result<CoreAgentEventProposal, DomainError> {
    let entry = ContextEntryInput {
        origin: Some(RUNNING_COMMAND_NOTE_ORIGIN.to_owned()),
        kind: ContextEntryKind::Message {
            role: ContextMessageRole::User,
        },
        content: ContentRef {
            content_ref: BlobRef::from_bytes(text.as_bytes()),
            media_type: None,
            provider_kind: None,
        },
        preview: Some(text),
        provenance_ref: None,
        token_estimate: None,
    };
    let entries = context_entries_from_inputs(
        state,
        vec![(
            None,
            ContextEntrySource::Runtime {
                label: RUNNING_COMMAND_NOTE_SOURCE.to_owned(),
            },
            entry,
        )],
    )?;
    Ok(CoreAgentEventProposal::new(
        joins,
        CoreAgentEvent::Context(ContextEvent::entries_applied(
            state.context.revision,
            entries,
        )),
    ))
}

/// Whether the harness wrote this entry about running commands.
pub fn is_running_command_note(entry: &ContextEntry) -> bool {
    matches!(&entry.source, ContextEntrySource::Runtime { label } if label == RUNNING_COMMAND_NOTE_SOURCE)
}

/// Texts the harness wrote itself into `events`. Nobody else has their content, so
/// whoever stores the events stores these first, each under the digest of its bytes.
pub fn harness_written_texts(events: &[UncommittedStoredEvent]) -> Vec<String> {
    events
        .iter()
        .filter(|event| CoreAgentCodec::adds_context_entries(&event.event))
        .filter_map(|event| CoreAgentCodec.decode_event(&event.event).ok())
        .filter_map(|event| match event {
            CoreAgentEvent::Context(ContextEvent::EntriesApplied { entries, .. }) => Some(entries),
            _ => None,
        })
        .flatten()
        .filter(is_running_command_note)
        .filter_map(|entry| entry.preview)
        .collect()
}
