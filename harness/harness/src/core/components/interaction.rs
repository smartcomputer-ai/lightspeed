//! Interactions: requests a run raises for a response from outside the run.
//!
//! An approval asks for a decision that grants authority, such as running an
//! MCP tool call. An input request asks for information, such as the answer to
//! a question. A blocking interaction holds a call of its run until it is
//! answered and ends with that run. A non-blocking one holds nothing: it stays
//! open across runs, and an accepted response reaches the session as input.
//! Nothing here assumes that a person responds.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    BlobRef, ContextEntryInput, CoreAgentEvent, CoreAgentEventProposal, CoreAgentJoins,
    CoreAgentState, CoreAgentStatus, DomainError, InteractionId, RunConfig, RunId, RunStatus,
    SubmissionId, ToolBatchId, ToolCallId,
};

pub const MAX_INTERACTION_NOTE_BYTES: usize = 2_000;
/// Fields one interaction may request.
pub const MAX_INTERACTION_FIELDS: usize = 16;
/// Bytes of a message, title, description or choice label.
pub const MAX_INTERACTION_TEXT_BYTES: usize = 4_000;
/// Bytes of a field id.
pub const MAX_INTERACTION_KEY_BYTES: usize = 128;
/// Options one choice field may offer.
pub const MAX_INTERACTION_CHOICES: usize = 32;
/// Bytes of one text answer.
pub const MAX_INTERACTION_ANSWER_BYTES: usize = 8_000;
/// Non-blocking interactions a session holds open at once.
pub const MAX_OPEN_INTERACTIONS: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionEvent {
    Requested {
        interaction: InteractionRequest,
    },
    RunParked {
        run_id: RunId,
    },
    /// The run is off its interaction park: no blocking interaction remains
    /// and no batch holds it parked. Its next step may be a call that is
    /// already started, so this is the only record that the wait ended.
    RunUnparked {
        run_id: RunId,
    },
    /// `run_id` is the run that raised the interaction, which for a
    /// non-blocking interaction may have ended.
    Responded {
        interaction_id: InteractionId,
        run_id: RunId,
        action: InteractionAction,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        values: InteractionValues,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        responded_by: Option<crate::Attribution>,
    },
    /// Ended without a response, as when its run ends first.
    Expired {
        interaction_id: InteractionId,
        run_id: RunId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionKind {
    /// A decision that grants authority to act.
    Approval,
    /// Information the run asked for.
    Input,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionRequest {
    pub interaction_id: InteractionId,
    pub run_id: RunId,
    pub kind: InteractionKind,
    pub subject: InteractionSubject,
    /// What a response supplies. Empty for a plain decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<InteractionField>,
    pub continuation: InteractionContinuation,
}

impl InteractionRequest {
    pub fn is_blocking(&self) -> bool {
        self.continuation.is_blocking()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum InteractionSubject {
    McpToolCall {
        server_id: String,
        server_label: String,
        tool_name: String,
        arguments_ref: BlobRef,
    },
    /// A question the run asked. Its fields say what an answer supplies.
    Question { message: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum InteractionContinuation {
    ProviderMcp {
        provider_request_id: String,
    },
    /// Provider call ids are unique only within a batch, so the batch is part
    /// of what a response answers: a later call reusing the id asks again.
    RuntimeMcp {
        batch_id: ToolBatchId,
        call_id: ToolCallId,
    },
    /// Holds nothing. An accepted response reaches the session as input.
    Input,
}

impl InteractionContinuation {
    pub fn is_blocking(&self) -> bool {
        !matches!(self, Self::Input)
    }
}

/// One value a response supplies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionField {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    pub input: InteractionFieldInput,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum InteractionFieldInput {
    Text {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_length: Option<u32>,
    },
    Number {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        integer: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minimum: Option<serde_json::Number>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        maximum: Option<serde_json::Number>,
    },
    Boolean,
    Choice {
        options: Vec<InteractionChoice>,
        /// Several options may be chosen; the value is a list.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        multiple: bool,
        /// A value outside the options is accepted as the responder's own answer.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_other: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionChoice {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InteractionValue {
    Boolean(bool),
    Number(serde_json::Number),
    Text(String),
    List(Vec<String>),
}

pub type InteractionValues = BTreeMap<String, InteractionValue>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionAction {
    Accept,
    Decline,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionResponseCommand {
    pub interaction_id: InteractionId,
    pub action: InteractionAction,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: InteractionValues,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Who responded, as the API boundary attributed the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responded_by: Option<crate::Attribution>,
    /// The provider continuation context a provider MCP approval requires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<ContextEntryInput>,
    /// How a response to a non-blocking interaction reaches the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<InteractionDelivery>,
}

/// The input that carries a non-blocking response. It steers the active run
/// when one accepts steering, and otherwise starts a run with `run_config`.
/// A decline reaches only the run that raised the interaction, while it is
/// active.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionDelivery {
    pub submission_id: SubmissionId,
    pub input: Vec<ContextEntryInput>,
    pub run_config: RunConfig,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedApprovalRequest {
    pub subject: InteractionSubject,
    pub continuation: InteractionContinuation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionStatus {
    Open,
    Accepted,
    Declined,
    Expired,
}

impl InteractionStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Open)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionRecord {
    pub request: InteractionRequest,
    /// Wall-clock time of the request event, retained so summary readers do
    /// not have to rescan the event log for it.
    #[serde(default)]
    pub requested_at_ms: u64,
    pub status: InteractionStatus,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: InteractionValues,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Who responded, as the API boundary attributed the request.
    pub responded_by: Option<crate::Attribution>,
}

/// The tool effect that raises a non-blocking question for the run whose call
/// produced it. Its data holds the message and the JSON of the fields.
pub const INTERACTION_REQUEST_EFFECT_KIND: &str = "interaction.request";
const EFFECT_MESSAGE: &str = "message";
const EFFECT_FIELDS: &str = "fields";

/// A question the harness refused to raise because the session holds as many
/// open interactions as it may.
pub const INTERACTION_LIMIT_CONTENT: &str = "tool call rejected: this session already holds the most open questions it may; wait for answers before asking more\n";

pub fn interaction_limit_ref() -> BlobRef {
    BlobRef::from_bytes(INTERACTION_LIMIT_CONTENT.as_bytes())
}

/// The effect a question tool returns. The fields must already be valid.
pub fn interaction_request_effect(message: &str, fields: &[InteractionField]) -> crate::ToolEffect {
    crate::ToolEffect {
        kind: INTERACTION_REQUEST_EFFECT_KIND.to_owned(),
        data: BTreeMap::from([
            (EFFECT_MESSAGE.to_owned(), message.to_owned()),
            (
                EFFECT_FIELDS.to_owned(),
                serde_json::to_string(fields).expect("fields serialize"),
            ),
        ]),
        refs: BTreeMap::new(),
    }
}

/// The question an effect raises, checked against the interaction limits.
pub(crate) fn interaction_request_from_effect(
    effect: &crate::ToolEffect,
) -> Result<Option<(String, Vec<InteractionField>)>, DomainError> {
    if effect.kind != INTERACTION_REQUEST_EFFECT_KIND {
        return Ok(None);
    }
    let invalid = |message: String| {
        DomainError::InvariantViolation(format!("interaction request effect: {message}"))
    };
    let message = effect
        .data
        .get(EFFECT_MESSAGE)
        .cloned()
        .ok_or_else(|| invalid("missing message".to_owned()))?;
    let fields: Vec<InteractionField> = match effect.data.get(EFFECT_FIELDS) {
        Some(fields) => serde_json::from_str(fields).map_err(|error| invalid(error.to_string()))?,
        None => Vec::new(),
    };
    validate_interaction_message(&message).map_err(invalid)?;
    validate_interaction_fields(&fields).map_err(invalid)?;
    Ok(Some((message, fields)))
}

/// Checks a requested form against the interaction limits.
pub fn validate_interaction_fields(fields: &[InteractionField]) -> Result<(), String> {
    if fields.len() > MAX_INTERACTION_FIELDS {
        return Err(format!(
            "an interaction requests at most {MAX_INTERACTION_FIELDS} fields"
        ));
    }
    let mut ids = std::collections::BTreeSet::new();
    for field in fields {
        validate_key("field id", &field.id)?;
        if !ids.insert(field.id.as_str()) {
            return Err(format!("field id `{}` is repeated", field.id));
        }
        for text in [&field.title, &field.description].into_iter().flatten() {
            validate_text("field text", text)?;
        }
        if let InteractionFieldInput::Choice { options, .. } = &field.input {
            if options.is_empty() || options.len() > MAX_INTERACTION_CHOICES {
                return Err(format!(
                    "field `{}` must offer between 1 and {MAX_INTERACTION_CHOICES} options",
                    field.id
                ));
            }
            let mut values = std::collections::BTreeSet::new();
            for option in options {
                if option.value.is_empty() {
                    return Err(format!("field `{}` has an empty option", field.id));
                }
                validate_text("option value", &option.value)?;
                if !values.insert(option.value.as_str()) {
                    return Err(format!(
                        "field `{}` repeats option `{}`",
                        field.id, option.value
                    ));
                }
                if let Some(label) = &option.label {
                    validate_text("option label", label)?;
                }
            }
        }
    }
    Ok(())
}

/// Checks a question's message against the interaction limits.
pub fn validate_interaction_message(message: &str) -> Result<(), String> {
    if message.trim().is_empty() {
        return Err("the message must not be empty".to_owned());
    }
    validate_text("message", message)
}

/// Checks response values against the fields they answer. A decline carries
/// no values.
pub fn validate_interaction_values(
    fields: &[InteractionField],
    action: InteractionAction,
    values: &InteractionValues,
) -> Result<(), String> {
    if action == InteractionAction::Decline {
        return if values.is_empty() {
            Ok(())
        } else {
            Err("a decline carries no values".to_owned())
        };
    }
    for key in values.keys() {
        if !fields.iter().any(|field| &field.id == key) {
            return Err(format!("`{key}` is not a requested field"));
        }
    }
    for field in fields {
        let Some(value) = values.get(&field.id) else {
            if field.required {
                return Err(format!("`{}` is required", field.id));
            }
            continue;
        };
        validate_value(field, value)?;
    }
    Ok(())
}

fn validate_value(field: &InteractionField, value: &InteractionValue) -> Result<(), String> {
    let id = &field.id;
    match (&field.input, value) {
        (InteractionFieldInput::Text { max_length }, InteractionValue::Text(text)) => {
            validate_answer(id, text)?;
            if max_length.is_some_and(|max| text.chars().count() > max as usize) {
                return Err(format!("`{id}` is longer than allowed"));
            }
            Ok(())
        }
        (
            InteractionFieldInput::Number {
                integer,
                minimum,
                maximum,
            },
            InteractionValue::Number(number),
        ) => {
            if *integer && !(number.is_i64() || number.is_u64()) {
                return Err(format!("`{id}` must be a whole number"));
            }
            let value = number.as_f64().unwrap_or(f64::NAN);
            let below = minimum
                .as_ref()
                .and_then(serde_json::Number::as_f64)
                .is_some_and(|min| value < min);
            let above = maximum
                .as_ref()
                .and_then(serde_json::Number::as_f64)
                .is_some_and(|max| value > max);
            if value.is_nan() || below || above {
                return Err(format!("`{id}` is out of range"));
            }
            Ok(())
        }
        (InteractionFieldInput::Boolean, InteractionValue::Boolean(_)) => Ok(()),
        (
            InteractionFieldInput::Choice {
                options,
                multiple: false,
                allow_other,
            },
            InteractionValue::Text(choice),
        ) => validate_choice(id, options, *allow_other, choice),
        (
            InteractionFieldInput::Choice {
                options,
                multiple: true,
                allow_other,
            },
            InteractionValue::List(choices),
        ) => {
            if choices.len() > MAX_INTERACTION_CHOICES {
                return Err(format!("`{id}` has too many choices"));
            }
            for choice in choices {
                validate_choice(id, options, *allow_other, choice)?;
            }
            Ok(())
        }
        _ => Err(format!("`{id}` has the wrong type of value")),
    }
}

fn validate_choice(
    id: &str,
    options: &[InteractionChoice],
    allow_other: bool,
    choice: &str,
) -> Result<(), String> {
    if options.iter().any(|option| option.value == choice) {
        return Ok(());
    }
    if allow_other {
        return validate_answer(id, choice);
    }
    Err(format!("`{choice}` is not an option of `{id}`"))
}

fn validate_answer(id: &str, text: &str) -> Result<(), String> {
    if text.len() > MAX_INTERACTION_ANSWER_BYTES {
        return Err(format!(
            "`{id}` is longer than {MAX_INTERACTION_ANSWER_BYTES} bytes"
        ));
    }
    Ok(())
}

fn validate_key(what: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_INTERACTION_KEY_BYTES {
        return Err(format!(
            "{what} must be between 1 and {MAX_INTERACTION_KEY_BYTES} bytes"
        ));
    }
    Ok(())
}

fn validate_text(what: &str, value: &str) -> Result<(), String> {
    if value.len() > MAX_INTERACTION_TEXT_BYTES {
        return Err(format!(
            "{what} is longer than {MAX_INTERACTION_TEXT_BYTES} bytes"
        ));
    }
    Ok(())
}

pub fn plan_interaction_next(
    state: &CoreAgentState,
) -> Result<Vec<CoreAgentEventProposal>, crate::PlanningError> {
    if state.lifecycle.status != CoreAgentStatus::Open {
        return Ok(Vec::new());
    }
    let Some(run) = state.runs.active.as_ref() else {
        return Ok(Vec::new());
    };
    if run.status != RunStatus::Running
        || run.active_turn_id.is_some()
        || run.active_tool_batch_id.is_some()
        || run.open_interactions().next().is_none()
        || crate::core::components::run::has_unstarted_tool_call_turn(run)
    {
        return Ok(Vec::new());
    }
    Ok(vec![CoreAgentEventProposal::new(
        CoreAgentJoins {
            run_id: Some(run.run_id),
            ..CoreAgentJoins::default()
        },
        CoreAgentEvent::Interaction(InteractionEvent::RunParked { run_id: run.run_id }),
    )])
}

/// `Expired` for each blocking interaction the run still waits on. They need
/// the run active, so a path ending the run puts them before its terminal
/// event. Non-blocking interactions outlive the run and stay open.
pub(crate) fn open_interaction_expirations(
    run: &crate::ActiveRun,
) -> impl Iterator<Item = CoreAgentEventProposal> + '_ {
    run.open_interactions().map(|record| {
        CoreAgentEventProposal::new(
            CoreAgentJoins {
                run_id: Some(run.run_id),
                ..CoreAgentJoins::default()
            },
            CoreAgentEvent::Interaction(InteractionEvent::Expired {
                interaction_id: record.request.interaction_id.clone(),
                run_id: run.run_id,
            }),
        )
    })
}

/// A settled blocking interaction has already reached what it answers: its
/// response context, or the call of a batch that has since closed. Only a
/// batch still open may yet read a runtime decision. A repeated response after
/// this finds nothing to answer.
pub(crate) fn prune_settled_interactions(run: &mut crate::ActiveRun) {
    let crate::ActiveRun {
        interactions,
        tool_batches,
        ..
    } = run;
    interactions.retain(|_, record| {
        !record.status.is_terminal()
            || matches!(
                &record.request.continuation,
                InteractionContinuation::RuntimeMcp { batch_id, .. }
                    if tool_batches.contains_key(batch_id)
            )
    });
}

/// The open record an interaction id names: a blocking one on the active run,
/// or a non-blocking one held by the session.
pub fn open_interaction<'a>(
    state: &'a CoreAgentState,
    interaction_id: &InteractionId,
) -> Option<&'a InteractionRecord> {
    state
        .runs
        .active
        .as_ref()
        .and_then(|run| run.interactions.get(interaction_id))
        .or_else(|| state.interactions.get(interaction_id))
        .filter(|record| record.status == InteractionStatus::Open)
}

pub(crate) fn apply_interaction_event(
    state: &mut CoreAgentState,
    event: &InteractionEvent,
    observed_at_ms: u64,
) -> Result<(), DomainError> {
    match event {
        InteractionEvent::Requested { interaction } => {
            let expected = state
                .id_cursors
                .last_interaction_id
                .checked_add(1)
                .ok_or_else(|| {
                    DomainError::InvariantViolation("interaction id cursor exhausted".into())
                })?;
            if interaction.interaction_id.as_str() != format!("interaction_{expected}") {
                return Err(DomainError::InvariantViolation(format!(
                    "expected interaction id interaction_{expected}, got {}",
                    interaction.interaction_id
                )));
            }
            validate_interaction_fields(&interaction.fields)
                .map_err(DomainError::InvariantViolation)?;
            if let InteractionSubject::Question { message } = &interaction.subject {
                validate_interaction_message(message).map_err(DomainError::InvariantViolation)?;
            }
            let record = InteractionRecord {
                request: interaction.clone(),
                requested_at_ms: observed_at_ms,
                status: InteractionStatus::Open,
                values: InteractionValues::new(),
                note: None,
                responded_by: None,
            };
            let run = state.runs.active.as_mut().ok_or_else(|| {
                DomainError::InvariantViolation("interaction request requires an active run".into())
            })?;
            if run.run_id != interaction.run_id || run.status != RunStatus::Running {
                return Err(DomainError::InvariantViolation(
                    "interaction request does not match the active run".into(),
                ));
            }
            if interaction.is_blocking() {
                if run
                    .interactions
                    .values()
                    .any(|record| record.request.continuation == interaction.continuation)
                {
                    return Err(DomainError::InvariantViolation(
                        "duplicate interaction continuation".into(),
                    ));
                }
                run.interactions
                    .insert(interaction.interaction_id.clone(), record);
            } else {
                if state.interactions.len() >= MAX_OPEN_INTERACTIONS {
                    return Err(DomainError::InvariantViolation(format!(
                        "a session holds at most {MAX_OPEN_INTERACTIONS} open interactions"
                    )));
                }
                state
                    .interactions
                    .insert(interaction.interaction_id.clone(), record);
            }
            state.id_cursors.last_interaction_id = expected;
            Ok(())
        }
        InteractionEvent::RunParked { run_id } => {
            let run = crate::core::components::run::active_run_mut(state, *run_id)?;
            if run.open_interactions().next().is_none() {
                return Err(DomainError::InvariantViolation(
                    "run cannot park without open blocking interactions".into(),
                ));
            }
            let runtime_batch_approval = run.active_tool_batch_id.is_some()
                && run.open_interactions().all(|record| {
                    matches!(
                        record.request.continuation,
                        InteractionContinuation::RuntimeMcp { .. }
                    )
                });
            if run.status != RunStatus::Running
                || run.active_turn_id.is_some()
                || (run.active_tool_batch_id.is_some() && !runtime_batch_approval)
            {
                return Err(DomainError::InvariantViolation(
                    "interaction parking requires an idle active run".into(),
                ));
            }
            run.status = RunStatus::Parked;
            Ok(())
        }
        InteractionEvent::RunUnparked { run_id } => {
            let run = crate::core::components::run::active_run_mut(state, *run_id)?;
            if run.status != RunStatus::Parked {
                return Err(DomainError::InvariantViolation(
                    "only a parked run can unpark".into(),
                ));
            }
            run.status = RunStatus::Running;
            Ok(())
        }
        InteractionEvent::Responded {
            interaction_id,
            run_id,
            action,
            values,
            note,
            responded_by,
        } => {
            let status = match action {
                InteractionAction::Accept => InteractionStatus::Accepted,
                InteractionAction::Decline => InteractionStatus::Declined,
            };
            if state.interactions.contains_key(interaction_id) {
                // A settled non-blocking interaction has nothing left to hold.
                let record = state.interactions.remove(interaction_id).expect("present");
                if record.request.run_id != *run_id {
                    return Err(DomainError::InvariantViolation(format!(
                        "interaction {interaction_id} was not raised by run {run_id}"
                    )));
                }
                return Ok(());
            }
            let record = blocking_record_mut(state, interaction_id, *run_id)?;
            record.status = status;
            record.values = values.clone();
            record.note = note.clone();
            record.responded_by = responded_by.clone();
            Ok(())
        }
        InteractionEvent::Expired {
            interaction_id,
            run_id,
        } => {
            if let Some(record) = state.interactions.remove(interaction_id) {
                if record.request.run_id != *run_id {
                    return Err(DomainError::InvariantViolation(format!(
                        "interaction {interaction_id} was not raised by run {run_id}"
                    )));
                }
                return Ok(());
            }
            blocking_record_mut(state, interaction_id, *run_id)?.status =
                InteractionStatus::Expired;
            Ok(())
        }
    }
}

fn blocking_record_mut<'a>(
    state: &'a mut CoreAgentState,
    interaction_id: &InteractionId,
    run_id: RunId,
) -> Result<&'a mut InteractionRecord, DomainError> {
    let run = crate::core::components::run::active_run_mut(state, run_id)?;
    let record = run.interactions.get_mut(interaction_id).ok_or_else(|| {
        DomainError::InvariantViolation(format!("unknown interaction {interaction_id}"))
    })?;
    if record.request.run_id != run_id || record.status != InteractionStatus::Open {
        return Err(DomainError::InvariantViolation(format!(
            "interaction {interaction_id} is not open for run {run_id}"
        )));
    }
    Ok(record)
}

pub fn validate_note(note: Option<&str>) -> Result<(), DomainError> {
    if let Some(note) = note {
        if note.trim() != note || note.is_empty() {
            return Err(DomainError::InvariantViolation(
                "interaction note must be non-empty and trimmed when present".into(),
            ));
        }
        if note.len() > MAX_INTERACTION_NOTE_BYTES {
            return Err(DomainError::InvariantViolation(format!(
                "interaction note is too long: {} bytes, max {MAX_INTERACTION_NOTE_BYTES}",
                note.len()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn active_state() -> CoreAgentState {
        let mut state = CoreAgentState::new();
        state.lifecycle.status = CoreAgentStatus::Open;
        state.runs.active = Some(crate::ActiveRun {
            context_recovery: Default::default(),
            run_id: RunId::new(1),
            status: RunStatus::Running,
            submission_id: None,
            source: crate::RunSource::Input { input: Vec::new() },
            input_entry_ids: Vec::new(),
            input_consumed_by_turn_id: None,
            input_delivered: false,
            run_config: crate::RunConfig::default(),
            model_facts: Default::default(),
            awaiting_preparation: false,
            config_revision: 0,
            first_seq: crate::EventSeq::new(1),
            accepted_at_ms: 1,
            started_at_ms: Some(1),
            usage: None,
            steering: Vec::new(),
            turns: BTreeMap::new(),
            turn_count: 0,
            entry_guard_attempted: false,
            active_turn_id: None,
            active_tool_batch_id: None,
            interactions: BTreeMap::new(),
            parked_tool_batch: None,
            tool_batches: BTreeMap::new(),
            completed_tool_batches: BTreeMap::new(),
            notify_on_terminal: Vec::new(),
            running_commands_question: None,
        });
        state
    }

    fn id(number: u64) -> InteractionId {
        InteractionId::try_new(format!("interaction_{number}")).expect("interaction id")
    }

    fn request(number: u64, provider_request_id: &str) -> InteractionRequest {
        InteractionRequest {
            interaction_id: id(number),
            run_id: RunId::new(1),
            kind: InteractionKind::Approval,
            subject: InteractionSubject::McpToolCall {
                server_id: "mail".to_owned(),
                server_label: "mail".to_owned(),
                tool_name: "send".to_owned(),
                arguments_ref: BlobRef::from_bytes(format!("{{\"n\":{number}}}").as_bytes()),
            },
            fields: Vec::new(),
            continuation: InteractionContinuation::ProviderMcp {
                provider_request_id: provider_request_id.to_owned(),
            },
        }
    }

    fn question(number: u64) -> InteractionRequest {
        InteractionRequest {
            interaction_id: id(number),
            run_id: RunId::new(1),
            kind: InteractionKind::Input,
            subject: InteractionSubject::Question {
                message: "Which pattern?".to_owned(),
            },
            fields: vec![choice_field(false, true)],
            continuation: InteractionContinuation::Input,
        }
    }

    fn choice_field(multiple: bool, allow_other: bool) -> InteractionField {
        InteractionField {
            id: "pattern".to_owned(),
            title: None,
            description: None,
            required: true,
            input: InteractionFieldInput::Choice {
                options: vec![
                    InteractionChoice {
                        value: "glider".to_owned(),
                        label: Some("Glider".to_owned()),
                    },
                    InteractionChoice {
                        value: "blinker".to_owned(),
                        label: None,
                    },
                ],
                multiple,
                allow_other,
            },
        }
    }

    fn respond(number: u64, action: InteractionAction) -> InteractionEvent {
        InteractionEvent::Responded {
            interaction_id: id(number),
            run_id: RunId::new(1),
            action,
            values: InteractionValues::new(),
            note: None,
            responded_by: None,
        }
    }

    #[test]
    fn blocking_interactions_are_run_owned_and_single_use_and_a_response_does_not_unpark() {
        let mut state = active_state();
        for interaction in [request(1, "mcpr_1"), request(2, "mcpr_2")] {
            apply_interaction_event(&mut state, &InteractionEvent::Requested { interaction }, 7)
                .expect("request");
        }
        apply_interaction_event(
            &mut state,
            &InteractionEvent::RunParked {
                run_id: RunId::new(1),
            },
            8,
        )
        .expect("park");

        apply_interaction_event(&mut state, &respond(1, InteractionAction::Accept), 9)
            .expect("first response");
        let run = state.runs.active.as_ref().expect("active run");
        assert_eq!(run.status, RunStatus::Parked);
        assert_eq!(run.open_interactions().count(), 1);

        let duplicate =
            apply_interaction_event(&mut state, &respond(1, InteractionAction::Decline), 10)
                .expect_err("an interaction is single use");
        assert!(matches!(duplicate, DomainError::InvariantViolation(_)));

        apply_interaction_event(&mut state, &respond(2, InteractionAction::Decline), 11)
            .expect("last response");
        let run = state.runs.active.as_ref().expect("active run");
        assert_eq!(run.status, RunStatus::Parked);
        apply_interaction_event(
            &mut state,
            &InteractionEvent::RunUnparked {
                run_id: RunId::new(1),
            },
            12,
        )
        .expect("unpark");
        let run = state.runs.active.as_ref().expect("active run");
        assert_eq!(run.status, RunStatus::Running);
        assert_eq!(run.interactions.len(), 2);
        assert_eq!(state.id_cursors.last_interaction_id, 2);
    }

    #[test]
    fn expiry_is_terminal_without_becoming_a_response() {
        let mut state = active_state();
        let interaction = request(1, "mcpr_1");
        let interaction_id = interaction.interaction_id.clone();
        apply_interaction_event(&mut state, &InteractionEvent::Requested { interaction }, 7)
            .expect("request");
        apply_interaction_event(
            &mut state,
            &InteractionEvent::Expired {
                interaction_id: interaction_id.clone(),
                run_id: RunId::new(1),
            },
            8,
        )
        .expect("expire");

        let record = state
            .runs
            .active
            .as_ref()
            .expect("run")
            .interactions
            .get(&interaction_id)
            .expect("interaction");
        assert_eq!(record.status, InteractionStatus::Expired);
        assert!(record.note.is_none());
        assert!(record.responded_by.is_none());
    }

    #[test]
    fn a_non_blocking_interaction_is_held_by_the_session_and_outlives_its_run() {
        let mut state = active_state();
        apply_interaction_event(
            &mut state,
            &InteractionEvent::Requested {
                interaction: question(1),
            },
            7,
        )
        .expect("request");
        let run = state.runs.active.as_ref().expect("run");
        assert!(run.interactions.is_empty(), "the run is not held");
        assert_eq!(
            apply_interaction_event(
                &mut state,
                &InteractionEvent::RunParked {
                    run_id: RunId::new(1)
                },
                8
            )
            .expect_err("nothing blocks the run"),
            DomainError::InvariantViolation(
                "run cannot park without open blocking interactions".into()
            )
        );

        state.runs.active = None;
        assert!(open_interaction(&state, &id(1)).is_some());
        apply_interaction_event(&mut state, &respond(1, InteractionAction::Accept), 9)
            .expect("a response after the run ended");
        assert!(state.interactions.is_empty());
        assert!(open_interaction(&state, &id(1)).is_none());
    }

    #[test]
    fn a_session_holds_a_bounded_number_of_open_interactions() {
        let mut state = active_state();
        for number in 1..=MAX_OPEN_INTERACTIONS as u64 {
            apply_interaction_event(
                &mut state,
                &InteractionEvent::Requested {
                    interaction: question(number),
                },
                7,
            )
            .expect("request");
        }
        let error = apply_interaction_event(
            &mut state,
            &InteractionEvent::Requested {
                interaction: question(MAX_OPEN_INTERACTIONS as u64 + 1),
            },
            8,
        )
        .expect_err("over the limit");
        assert!(matches!(error, DomainError::InvariantViolation(_)));
    }

    #[test]
    fn values_must_answer_the_requested_fields() {
        let single = [choice_field(false, false)];
        let text = |value: &str| InteractionValue::Text(value.to_owned());
        let values = |value| InteractionValues::from([("pattern".to_owned(), value)]);
        let accept = InteractionAction::Accept;

        validate_interaction_values(&single, accept, &values(text("glider"))).expect("option");
        assert!(validate_interaction_values(&single, accept, &values(text("acorn"))).is_err());
        assert!(
            validate_interaction_values(&single, accept, &InteractionValues::new()).is_err(),
            "required"
        );
        assert!(
            validate_interaction_values(
                &single,
                accept,
                &InteractionValues::from([("other".to_owned(), text("x"))])
            )
            .is_err(),
            "unknown field"
        );
        assert!(
            validate_interaction_values(
                &single,
                InteractionAction::Decline,
                &values(text("glider"))
            )
            .is_err(),
            "a decline carries no values"
        );
        validate_interaction_values(
            &single,
            InteractionAction::Decline,
            &InteractionValues::new(),
        )
        .expect("plain decline");

        let own = [choice_field(false, true)];
        validate_interaction_values(&own, accept, &values(text("acorn"))).expect("own answer");

        let multiple = [choice_field(true, false)];
        validate_interaction_values(
            &multiple,
            accept,
            &values(InteractionValue::List(vec![
                "glider".into(),
                "blinker".into(),
            ])),
        )
        .expect("several options");
        assert!(validate_interaction_values(&multiple, accept, &values(text("glider"))).is_err());

        let number = [InteractionField {
            id: "count".to_owned(),
            title: None,
            description: None,
            required: false,
            input: InteractionFieldInput::Number {
                integer: true,
                minimum: Some(1.into()),
                maximum: Some(3.into()),
            },
        }];
        let count = |value: serde_json::Number| {
            InteractionValues::from([("count".to_owned(), InteractionValue::Number(value))])
        };
        validate_interaction_values(&number, accept, &count(2.into())).expect("in range");
        assert!(validate_interaction_values(&number, accept, &count(4.into())).is_err());
        assert!(
            validate_interaction_values(
                &number,
                accept,
                &count(serde_json::Number::from_f64(1.5).expect("finite"))
            )
            .is_err()
        );
    }

    #[test]
    fn requested_forms_are_bounded() {
        let mut repeated = vec![choice_field(false, false), choice_field(false, false)];
        assert!(validate_interaction_fields(&repeated).is_err());
        repeated.truncate(1);
        validate_interaction_fields(&repeated).expect("one field");
        let too_many = (0..=MAX_INTERACTION_FIELDS)
            .map(|index| InteractionField {
                id: format!("f{index}"),
                title: None,
                description: None,
                required: false,
                input: InteractionFieldInput::Boolean,
            })
            .collect::<Vec<_>>();
        assert!(validate_interaction_fields(&too_many).is_err());
    }

    #[test]
    fn values_keep_their_json_shape() {
        let values = InteractionValues::from([
            ("a".to_owned(), InteractionValue::Boolean(true)),
            ("b".to_owned(), InteractionValue::Number(2.into())),
            ("c".to_owned(), InteractionValue::Text("x".to_owned())),
            ("d".to_owned(), InteractionValue::List(vec!["y".to_owned()])),
        ]);
        let wire = serde_json::to_value(&values).expect("encode");
        assert_eq!(
            wire,
            serde_json::json!({"a": true, "b": 2, "c": "x", "d": ["y"]})
        );
        assert_eq!(
            serde_json::from_value::<InteractionValues>(wire).expect("decode"),
            values
        );
    }
}
