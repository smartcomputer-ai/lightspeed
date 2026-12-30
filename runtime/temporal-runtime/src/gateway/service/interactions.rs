//! Responses to session interactions. One path serves both engines: approvals
//! and questions, blocking or not. A non-blocking response carries the input
//! that reaches the session, which steers the active run or starts one.

use super::*;
use api::{
    InteractionResponseFailure, InteractionResponseFailureKind, InteractionResponseInput,
    InteractionResponseResult, InteractionResponseStatus, InteractionSubjectView, InteractionView,
};
use api_projection::{
    interaction_action_from_api, interaction_field_from_api, interaction_values_from_api,
};
use harness::external::{ExternalCodec, ExternalEvent};

pub(super) const MAX_RESPONSES: usize = 64;

/// Where a response ended up for the caller that sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum InteractionResponseOutcome {
    Responded {
        delivered_to: Option<RunId>,
    },
    /// Another response, or the end of its run, settled it first.
    Settled(InteractionResponseFailureKind),
    Rejected(String),
}

pub(super) fn response_failure(
    interaction_id: String,
    kind: InteractionResponseFailureKind,
    message: impl Into<String>,
) -> InteractionResponseResult {
    InteractionResponseResult {
        interaction_id,
        status: InteractionResponseStatus::Failed,
        delivered_to: None,
        failure: Some(InteractionResponseFailure {
            kind,
            message: message.into(),
        }),
    }
}

/// A response whose outcome could not be confirmed says so. Earlier entries of
/// the batch have already applied, so this never fails the whole call.
pub(super) fn response_result(
    interaction_id: String,
    outcome: Result<InteractionResponseOutcome, AgentApiError>,
) -> InteractionResponseResult {
    match outcome {
        Ok(InteractionResponseOutcome::Responded { delivered_to }) => InteractionResponseResult {
            interaction_id,
            status: InteractionResponseStatus::Responded,
            delivered_to: delivered_to.map(api_run_id),
            failure: None,
        },
        Ok(InteractionResponseOutcome::Settled(kind)) => {
            response_failure(interaction_id, kind, "the interaction is already settled")
        }
        Ok(InteractionResponseOutcome::Rejected(message)) => response_failure(
            interaction_id,
            InteractionResponseFailureKind::Rejected,
            message,
        ),
        Err(error) if error.kind == AgentApiErrorKind::OperationPending => {
            InteractionResponseResult {
                interaction_id,
                status: InteractionResponseStatus::Pending,
                delivered_to: None,
                failure: None,
            }
        }
        Err(error) => response_failure(
            interaction_id,
            InteractionResponseFailureKind::Internal,
            error.message,
        ),
    }
}

/// The display origin of the message that delivers an answer.
pub(super) fn answer_origin(interaction_id: &harness::InteractionId) -> String {
    format!("interaction:{interaction_id}")
}

/// The submission that carries a non-blocking response, so a retry lands once.
pub(super) fn answer_submission_id(interaction_id: &harness::InteractionId) -> SubmissionId {
    SubmissionId::new(format!("answer-{interaction_id}"))
}

/// The text a non-blocking response delivers: the question quoted, then the
/// answer. Agents read it as an ordinary message.
pub(super) fn answer_text(
    message: &str,
    fields: &[harness::InteractionField],
    action: harness::InteractionAction,
    values: &harness::InteractionValues,
    note: Option<&str>,
) -> String {
    let quoted = message
        .lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let body = match action {
        harness::InteractionAction::Decline => {
            "The question was dismissed without an answer.".to_owned()
        }
        harness::InteractionAction::Accept => {
            let answers = fields
                .iter()
                .filter_map(|field| values.get(&field.id).map(|value| (field, value)))
                .map(|(field, value)| {
                    let value = value_text(field, value);
                    if fields.len() == 1 {
                        value
                    } else {
                        format!("{}: {value}", field.title.as_deref().unwrap_or(&field.id))
                    }
                })
                .collect::<Vec<_>>();
            if answers.is_empty() {
                "(no answer)".to_owned()
            } else {
                answers.join("\n")
            }
        }
    };
    let mut text = format!("{quoted}\n\n{body}");
    if let Some(note) = note {
        text.push_str("\n\n");
        text.push_str(note);
    }
    text
}

fn value_text(field: &harness::InteractionField, value: &harness::InteractionValue) -> String {
    let label = |choice: &str| match &field.input {
        harness::InteractionFieldInput::Choice { options, .. } => options
            .iter()
            .find(|option| option.value == choice)
            .and_then(|option| option.label.clone())
            .unwrap_or_else(|| choice.to_owned()),
        _ => choice.to_owned(),
    };
    match value {
        harness::InteractionValue::Text(text) => label(text),
        harness::InteractionValue::Number(number) => number.to_string(),
        harness::InteractionValue::Boolean(true) => "yes".to_owned(),
        harness::InteractionValue::Boolean(false) => "no".to_owned(),
        harness::InteractionValue::List(choices) => choices
            .iter()
            .map(|choice| label(choice))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// The failure kind for an id that is not open: settled, expired, or unknown.
fn settled_kind(
    state: &harness::CoreAgentState,
    interaction_id: &harness::InteractionId,
) -> Option<InteractionResponseFailureKind> {
    let blocking = state
        .runs
        .active
        .as_ref()
        .and_then(|run| run.interactions.get(interaction_id))
        .map(|record| record.status);
    match blocking {
        Some(harness::InteractionStatus::Expired) => Some(InteractionResponseFailureKind::Expired),
        Some(_) => Some(InteractionResponseFailureKind::AlreadySettled),
        None => {
            let raised = interaction_id
                .as_str()
                .strip_prefix("interaction_")
                .and_then(|number| number.parse::<u64>().ok())
                .is_some_and(|number| number <= state.id_cursors.last_interaction_id);
            raised.then_some(InteractionResponseFailureKind::AlreadySettled)
        }
    }
}

/// A completed run no longer holds its steering batches, and even the
/// terminal run record can be pruned. Read the admission once settlement
/// is visible. A concurrent answer shares the ID but may have other input.
async fn settled_answer(
    store: &dyn SessionStore,
    session_id: &SessionId,
    action: harness::InteractionAction,
    delivery: &harness::InteractionDelivery,
) -> Result<InteractionResponseOutcome, AgentApiError> {
    use harness::{CoreAgentEvent::Run, RunEvent};
    let receipt = store
        .native_submission_event(session_id, &delivery.submission_id)
        .await
        .map_err(map_session_store_error)?;
    let delivered_to = match receipt.map(|entry| entry.event) {
        Some(Run(RunEvent::Accepted(run)))
            if matches!(&run.source, harness::RunSource::Input { input } if input == &delivery.input)
                && run.run_config == delivery.run_config =>
        {
            Some(run.run_id)
        }
        Some(Run(RunEvent::SteeringAccepted { run_id, input, .. })) if input == delivery.input => {
            Some(run_id)
        }
        // A decline has no delivery once the originating run has ended.
        None if action == harness::InteractionAction::Decline => None,
        _ => {
            return Ok(InteractionResponseOutcome::Settled(
                InteractionResponseFailureKind::AlreadySettled,
            ));
        }
    };
    Ok(InteractionResponseOutcome::Responded { delivered_to })
}

impl GatewayAgentApi {
    pub(super) async fn respond_interactions_in(
        &self,
        params: InteractionsRespondParams,
    ) -> Result<InteractionsRespondResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_INTERACTIONS_RESPOND,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        if params.responses.is_empty() || params.responses.len() > MAX_RESPONSES {
            return Err(AgentApiError::invalid_request(format!(
                "session/interactions/respond requires 1 to {MAX_RESPONSES} responses"
            )));
        }
        let record = self.load_session_record(&session_id).await?;
        if record.lifecycle_status != harness::storage::SessionLifecycleStatus::Open {
            return Err(AgentApiError::rejected(format!(
                "session is not open: {session_id}"
            )));
        }
        let results = if record.engine == harness::storage::SessionEngine::External {
            self.respond_external_interactions(&record, params.responses)
                .await?
        } else {
            self.respond_core_interactions(record, params.responses)
                .await?
        };
        Ok(InteractionsRespondResponse { results })
    }

    async fn respond_core_interactions(
        &self,
        record: harness::storage::SessionRecord,
        inputs: Vec<InteractionResponseInput>,
    ) -> Result<Vec<InteractionResponseResult>, AgentApiError> {
        let session_id = record.session_id.clone();
        let loaded = self.load_core_state(record).await?;
        let session_config =
            loaded.state.lifecycle.config.clone().ok_or_else(|| {
                AgentApiError::rejected(format!("session is not open: {session_id}"))
            })?;
        let responded_by = self.requested_by()?;
        let started = Instant::now();
        let mut seen = BTreeSet::new();
        let mut results = Vec::with_capacity(inputs.len());
        for input in inputs {
            let Some((id, action, values)) = self.checked_input(&input, &mut seen, &mut results)
            else {
                continue;
            };
            let Some(open) = harness::open_interaction(&loaded.state, &id) else {
                let kind = settled_kind(&loaded.state, &id)
                    .unwrap_or(InteractionResponseFailureKind::Unknown);
                results.push(response_failure(
                    input.interaction_id,
                    kind,
                    "the interaction is not open",
                ));
                continue;
            };
            if let Err(message) =
                harness::validate_interaction_values(&open.request.fields, action, &values)
            {
                results.push(response_failure(
                    input.interaction_id,
                    InteractionResponseFailureKind::InvalidValues,
                    message,
                ));
                continue;
            }
            let response = match &open.request.continuation {
                harness::InteractionContinuation::ProviderMcp {
                    provider_request_id,
                } => {
                    let approve = action == harness::InteractionAction::Accept;
                    let (bytes, entry) = temporal_workflow::provider_mcp_approval_response(
                        provider_request_id,
                        approve,
                        if approve {
                            "MCP tool call approved"
                        } else {
                            "MCP tool call rejected"
                        },
                    );
                    self.store
                        .put_bytes(bytes)
                        .await
                        .map_err(|error| AgentApiError::internal(error.to_string()))?;
                    Some(entry)
                }
                harness::InteractionContinuation::RuntimeMcp { .. }
                | harness::InteractionContinuation::Input => None,
            };
            let delivery = if open.request.is_blocking() {
                None
            } else {
                let message = match &open.request.subject {
                    harness::InteractionSubject::Question { message } => message.as_str(),
                    harness::InteractionSubject::McpToolCall { tool_name, .. } => tool_name,
                };
                let text = answer_text(
                    message,
                    &open.request.fields,
                    action,
                    &values,
                    input.note.as_deref(),
                );
                Some(harness::InteractionDelivery {
                    submission_id: answer_submission_id(&id),
                    input: self.answer_input(&id, text).await?,
                    run_config: api_config::run_config_for_start(&session_config, None)?,
                })
            };
            let token = self
                .submit_core_command(
                    &session_id,
                    CoreAgentCommand::RespondInteraction(harness::InteractionResponseCommand {
                        interaction_id: id.clone(),
                        action,
                        values,
                        note: input.note,
                        responded_by: responded_by.clone(),
                        response,
                        delivery: delivery.clone(),
                    }),
                )
                .await;
            let outcome = match token {
                Ok(token) => {
                    self.wait_for_interaction_response(
                        &session_id,
                        &id,
                        action,
                        delivery.as_ref(),
                        &token,
                        started,
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            results.push(response_result(input.interaction_id, outcome));
        }
        Ok(results)
    }

    /// The checks every response passes before its engine sees it. A failed
    /// check records the failure and yields nothing.
    fn checked_input(
        &self,
        input: &InteractionResponseInput,
        seen: &mut BTreeSet<harness::InteractionId>,
        results: &mut Vec<InteractionResponseResult>,
    ) -> Option<(
        harness::InteractionId,
        harness::InteractionAction,
        harness::InteractionValues,
    )> {
        let id = match harness::InteractionId::try_new(input.interaction_id.clone()) {
            Ok(id) => id,
            Err(error) => {
                results.push(response_failure(
                    input.interaction_id.clone(),
                    InteractionResponseFailureKind::InvalidId,
                    error.to_string(),
                ));
                return None;
            }
        };
        if !seen.insert(id.clone()) {
            results.push(response_failure(
                input.interaction_id.clone(),
                InteractionResponseFailureKind::Duplicate,
                "duplicate interaction id in the batch",
            ));
            return None;
        }
        if let Err(error) = harness::validate_note(input.note.as_deref()) {
            results.push(response_failure(
                input.interaction_id.clone(),
                InteractionResponseFailureKind::InvalidNote,
                error.message(),
            ));
            return None;
        }
        Some((
            id,
            interaction_action_from_api(input.action),
            interaction_values_from_api(&input.values),
        ))
    }

    /// The message that carries an answer. Its origin names the interaction, so
    /// a transcript can show the answer with its question instead.
    async fn answer_input(
        &self,
        interaction_id: &harness::InteractionId,
        text: String,
    ) -> Result<Vec<ContextEntryInput>, AgentApiError> {
        run_input_from_api(
            self.store.as_ref(),
            &[InputItem::Text {
                origin: Some(answer_origin(interaction_id)),
                provenance_ref: None,
                text,
            }],
        )
        .await
    }

    /// Waits until the response applied or lost. The caller saw the interaction
    /// open, so one that is gone was settled; a refusal of this very command is
    /// checked first.
    async fn wait_for_interaction_response(
        &self,
        session_id: &SessionId,
        interaction_id: &harness::InteractionId,
        action: harness::InteractionAction,
        delivery: Option<&harness::InteractionDelivery>,
        correlation_token: &str,
        started: Instant,
    ) -> Result<InteractionResponseOutcome, AgentApiError> {
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        );
        loop {
            if started.elapsed() > self.operation_timeout {
                return Err(AgentApiError::operation_pending(format!(
                    "the response has not been admitted yet and can still apply: {interaction_id}"
                )));
            }
            let mut lost_race = false;
            if let Some(status) = self.query_status_optional(session_id).await? {
                if let Some(failure) = workflow::admission_failure(&status, correlation_token) {
                    let settled = failure.rejection.as_ref().is_some_and(|rejection| {
                        rejection.kind == harness::CommandRejectionKind::InteractionAlreadySettled
                    });
                    if !settled {
                        return Ok(InteractionResponseOutcome::Rejected(
                            failure.api_error().message,
                        ));
                    }
                    lost_race = true;
                }
                if let Some(error) = status.fatal_error {
                    return Err(AgentApiError::internal(format!(
                        "agent workflow reported error: {error}"
                    )));
                }
            }
            let loaded = self.load_session_state(session_id).await?;
            let state = &loaded.state;
            if lost_race {
                return Ok(InteractionResponseOutcome::Settled(
                    settled_kind(state, interaction_id)
                        .unwrap_or(InteractionResponseFailureKind::AlreadySettled),
                ));
            }
            if let Some(delivery) = delivery
                && harness::open_interaction(state, interaction_id).is_none()
            {
                return settled_answer(self.store.as_ref(), session_id, action, delivery).await;
            }
            let blocking = state
                .runs
                .active
                .as_ref()
                .and_then(|run| run.interactions.get(interaction_id))
                .map(|record| record.status);
            match blocking {
                Some(status) if status == settled_status(action) => {
                    return Ok(InteractionResponseOutcome::Responded { delivered_to: None });
                }
                Some(harness::InteractionStatus::Open) => {}
                Some(harness::InteractionStatus::Expired) => {
                    return Ok(InteractionResponseOutcome::Settled(
                        InteractionResponseFailureKind::Expired,
                    ));
                }
                Some(_) => {
                    return Ok(InteractionResponseOutcome::Settled(
                        InteractionResponseFailureKind::AlreadySettled,
                    ));
                }
                None if harness::open_interaction(state, interaction_id).is_none() => {
                    return Ok(InteractionResponseOutcome::Responded { delivered_to: None });
                }
                None => {}
            }
            store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
        }
    }

    /// Open interactions of an external session, oldest first: those of its
    /// active run and the questions earlier runs left open.
    pub(super) async fn external_open_interactions(
        &self,
        record: &harness::storage::SessionRecord,
    ) -> Result<Vec<InteractionView>, AgentApiError> {
        let mut runs = record
            .summary
            .external_open_questions
            .values()
            .copied()
            .collect::<BTreeSet<_>>();
        runs.extend(record.summary.active_external_run_id);
        let mut views = Vec::new();
        for run in runs {
            views.extend(
                self.external_run(record, RunId::new(run))
                    .await?
                    .pending_interactions(),
            );
        }
        views.sort_by_key(|view| {
            view.interaction_id
                .strip_prefix("interaction_")
                .and_then(|number| number.parse::<u64>().ok())
                .unwrap_or(u64::MAX)
        });
        Ok(views)
    }

    async fn respond_external_interactions(
        &self,
        record: &harness::storage::SessionRecord,
        inputs: Vec<InteractionResponseInput>,
    ) -> Result<Vec<InteractionResponseResult>, AgentApiError> {
        let session_id = &record.session_id;
        let responded_by = self.requested_by()?;
        let deadline = Instant::now() + self.operation_timeout;
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        );
        let mut seen = BTreeSet::new();
        let mut results = Vec::new();
        let mut open = self.external_open_interactions(record).await?;
        for input in inputs {
            let Some((id, action, values)) = self.checked_input(&input, &mut seen, &mut results)
            else {
                continue;
            };
            let Some(view) = open
                .iter()
                .find(|view| view.interaction_id == input.interaction_id)
                .cloned()
            else {
                results.push(response_failure(
                    input.interaction_id,
                    InteractionResponseFailureKind::Unknown,
                    "the interaction is not open",
                ));
                continue;
            };
            let fields = view
                .fields
                .iter()
                .map(interaction_field_from_api)
                .collect::<Vec<_>>();
            if let Err(message) = harness::validate_interaction_values(&fields, action, &values) {
                results.push(response_failure(
                    input.interaction_id,
                    InteractionResponseFailureKind::InvalidValues,
                    message,
                ));
                continue;
            }
            let run_id = parse_api_run_id(&view.run_id)?;
            let requires_delivery = !view.blocking && action == harness::InteractionAction::Accept;
            let delivery = if view.blocking {
                None
            } else {
                let message = match &view.subject {
                    InteractionSubjectView::Question { message } => message.as_str(),
                    InteractionSubjectView::ExternalAgent { title, .. } => title.as_str(),
                    InteractionSubjectView::McpToolCall { tool_name, .. } => tool_name.as_str(),
                };
                let text = answer_text(message, &fields, action, &values, input.note.as_deref());
                Some(harness::InteractionDelivery {
                    submission_id: answer_submission_id(&id),
                    input: self.answer_input(&id, text).await?,
                    run_config: RunConfig::default(),
                })
            };
            let token = self
                .submit_core_command(
                    session_id,
                    CoreAgentCommand::RespondInteraction(harness::InteractionResponseCommand {
                        interaction_id: id.clone(),
                        action,
                        values,
                        note: input.note,
                        responded_by: responded_by.clone(),
                        response: None,
                        delivery,
                    }),
                )
                .await?;
            let outcome = loop {
                let status = self.query_status_optional(session_id).await;
                let entries = self
                    .external_run_entries(session_id, run_id.as_u64() + 1, 1)
                    .await?;
                if let Some(outcome) = external_interaction_outcome(
                    &entries,
                    id.as_str(),
                    action,
                    &token,
                    requires_delivery,
                )? {
                    break Ok(outcome);
                }
                if let Some(status) = status?
                    && let Err(error) = workflow::check_command_status(&status, &token)
                {
                    break if matches!(
                        error.kind,
                        AgentApiErrorKind::Rejected
                            | AgentApiErrorKind::InvalidRequest
                            | AgentApiErrorKind::Conflict
                            | AgentApiErrorKind::SessionCapabilityUnavailable
                    ) {
                        Ok(InteractionResponseOutcome::Rejected(error.message))
                    } else {
                        Err(error)
                    };
                }
                if Instant::now() >= deadline {
                    break Err(AgentApiError::operation_pending(
                        "the response to the external agent is pending",
                    ));
                }
                store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
            };
            results.push(response_result(input.interaction_id, outcome));
            open.retain(|view| view.interaction_id != id.as_str());
        }
        Ok(results)
    }
}

fn settled_status(action: harness::InteractionAction) -> harness::InteractionStatus {
    match action {
        harness::InteractionAction::Accept => harness::InteractionStatus::Accepted,
        harness::InteractionAction::Decline => harness::InteractionStatus::Declined,
    }
}

/// A detached answer is confirmed only when the response records its delivery.
fn external_interaction_outcome(
    entries: &[harness::storage::StoredSessionEntry],
    interaction_id: &str,
    requested_action: harness::InteractionAction,
    token: &str,
    requires_delivery: bool,
) -> Result<Option<InteractionResponseOutcome>, AgentApiError> {
    for entry in entries.iter().rev().filter(|entry| {
        matches!(
            entry.event.kind.as_str(),
            harness::external::kind::INTERACTION_RESPONDED
                | harness::external::kind::INTERACTION_EXPIRED
        )
    }) {
        match ExternalCodec
            .decode_event(&entry.event)
            .map_err(|e| AgentApiError::internal(e.to_string()))?
        {
            ExternalEvent::InteractionResponded {
                interaction_id: id,
                action,
                delivered_to,
                correlation_token,
                ..
            } if id == interaction_id => {
                if correlation_token.as_deref() != Some(token) || action != requested_action {
                    return Ok(Some(InteractionResponseOutcome::Settled(
                        InteractionResponseFailureKind::AlreadySettled,
                    )));
                }
                if requires_delivery && delivered_to.is_none() {
                    return Ok(None);
                }
                return Ok(Some(InteractionResponseOutcome::Responded {
                    delivered_to: delivered_to.map(RunId::new),
                }));
            }
            ExternalEvent::InteractionExpired {
                interaction_id: id, ..
            } if id == interaction_id => {
                return Ok(Some(InteractionResponseOutcome::Settled(
                    InteractionResponseFailureKind::Expired,
                )));
            }
            _ => {}
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_submission_ids_cannot_claim_internal_delivery_receipts() {
        let interaction = harness::InteractionId::new("interaction_42");
        for id in [
            answer_submission_id(&interaction),
            harness::PromiseId::from_number(42).followup_submission_id(),
            temporal_workflow::subagent_submission_id("execution_42"),
        ] {
            assert_eq!(
                caller_submission_id(id.to_string()).unwrap_err().kind,
                AgentApiErrorKind::InvalidRequest
            );
        }
        let assigned = temporal_workflow::subagent_submission_id("execution_42").to_string();
        assert!(run_submission_id(assigned.clone(), true).is_ok());
        assert!(run_submission_id(assigned, false).is_err());
        assert!(caller_submission_id("answer-42".into()).is_ok());
        assert!(caller_submission_id("client:detached_promise_42".into()).is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_answer_receipts_outlive_the_run_and_identify_the_winning_input() {
        use harness::{
            CoreAgentCodec, CoreAgentEvent, RunEvent, UncommittedCoreAgentEvent,
            storage::{AppendSessionEvents, CreateSession, InMemorySessionStore},
        };
        let store = InMemorySessionStore::new();
        let session = SessionId::new("answers");
        store
            .create_session(CreateSession {
                session_id: session.clone(),
                metadata: Default::default(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let accept = harness::InteractionAction::Accept;
        let run_id = RunId::new(1);
        let mut delivery = harness::InteractionDelivery {
            submission_id: answer_submission_id(&harness::InteractionId::new("interaction_1")),
            input: vec![ContextEntryInput {
                kind: ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                content: harness::ContentRef::text(BlobRef::from_bytes(b"answer")),
                origin: None,
                provenance_ref: None,
                preview: None,
                token_estimate: None,
            }],
            run_config: Default::default(),
        };
        let encode = |event| {
            let submission_id = match &event {
                RunEvent::Accepted(run) => run.submission_id.clone(),
                RunEvent::SteeringAccepted { submission_id, .. } => Some(submission_id.clone()),
                _ => None,
            };
            CoreAgentCodec
                .encode_uncommitted(&UncommittedCoreAgentEvent {
                    observed_at_ms: 2,
                    joins: harness::CoreAgentJoins {
                        run_id: Some(run_id),
                        submission_id,
                        ..Default::default()
                    },
                    event: CoreAgentEvent::Run(event),
                })
                .unwrap()
        };
        let mut start = delivery.clone();
        start.submission_id = answer_submission_id(&harness::InteractionId::new("interaction_2"));
        store
            .append(AppendSessionEvents {
                session_id: session.clone(),
                expected_head: None,
                events: vec![
                    encode(RunEvent::Accepted(harness::AcceptedRunEvent {
                        run_id,
                        submission_id: Some(start.submission_id.clone()),
                        source: harness::RunSource::Input {
                            input: start.input.clone(),
                        },
                        run_config: Default::default(),
                        model_facts: Default::default(),
                        prepare_at_start: false,
                        config_revision: 0,
                        notify_on_terminal: Vec::new(),
                        requested_by: None,
                    })),
                    encode(RunEvent::Started { run_id }),
                    encode(RunEvent::SteeringAccepted {
                        run_id,
                        steering_id: harness::SteeringId::new(1),
                        submission_id: delivery.submission_id.clone(),
                        input: delivery.input.clone(),
                        requested_by: None,
                    }),
                    encode(RunEvent::Completed {
                        run_id,
                        output: None,
                    }),
                ],
            })
            .await
            .unwrap();
        for answer in [&delivery, &start] {
            assert_eq!(
                settled_answer(&store, &session, accept, answer)
                    .await
                    .unwrap(),
                InteractionResponseOutcome::Responded {
                    delivered_to: Some(run_id)
                }
            );
        }
        delivery.input[0].content = harness::ContentRef::text(BlobRef::from_bytes(b"other"));
        assert_eq!(
            settled_answer(&store, &session, accept, &delivery)
                .await
                .unwrap(),
            InteractionResponseOutcome::Settled(InteractionResponseFailureKind::AlreadySettled)
        );
        delivery.submission_id =
            answer_submission_id(&harness::InteractionId::new("interaction_3"));
        assert_eq!(
            settled_answer(
                &store,
                &session,
                harness::InteractionAction::Decline,
                &delivery
            )
            .await
            .unwrap(),
            InteractionResponseOutcome::Responded { delivered_to: None }
        );
    }

    #[test]
    fn detached_answer_requires_its_own_delivery_receipt() {
        use harness::session::{EventSeq, SessionPosition};
        use harness::storage::StoredSessionEntry;

        let action = harness::InteractionAction::Accept;
        let receipt = |delivered_to, token: &str| {
            let uncommitted = ExternalEvent::InteractionResponded {
                run_id: 1,
                interaction_id: "interaction_1".to_owned(),
                action,
                option_id: None,
                values: Default::default(),
                note: None,
                responded_by: None,
                delivered_to,
                correlation_token: Some(token.to_owned()),
            }
            .uncommitted(1)
            .unwrap();
            StoredSessionEntry {
                position: SessionPosition {
                    seq: EventSeq::new(1),
                },
                observed_at_ms: uncommitted.observed_at_ms,
                joins: uncommitted.joins,
                event: uncommitted.event,
            }
        };
        let outcome = |entry, requires_delivery| {
            external_interaction_outcome(
                &[entry],
                "interaction_1",
                action,
                "own",
                requires_delivery,
            )
            .unwrap()
        };
        assert_eq!(outcome(receipt(None, "own"), true), None);
        assert_eq!(
            outcome(receipt(Some(2), "own"), true),
            Some(InteractionResponseOutcome::Responded {
                delivered_to: Some(RunId::new(2)),
            })
        );
        assert_eq!(
            outcome(receipt(Some(2), "other"), true),
            Some(InteractionResponseOutcome::Settled(
                InteractionResponseFailureKind::AlreadySettled,
            ))
        );
        assert_eq!(
            outcome(receipt(None, "own"), false),
            Some(InteractionResponseOutcome::Responded { delivered_to: None })
        );
    }

    fn field(
        id: &str,
        title: Option<&str>,
        input: harness::InteractionFieldInput,
    ) -> harness::InteractionField {
        harness::InteractionField {
            id: id.to_owned(),
            title: title.map(str::to_owned),
            description: None,
            required: false,
            input,
        }
    }

    #[test]
    fn an_answer_quotes_its_question_and_shows_choice_labels() {
        let choice = field(
            "pattern",
            None,
            harness::InteractionFieldInput::Choice {
                options: vec![harness::InteractionChoice {
                    value: "glider".to_owned(),
                    label: Some("Glider".to_owned()),
                }],
                multiple: false,
                allow_other: true,
            },
        );
        let values = harness::InteractionValues::from([(
            "pattern".to_owned(),
            harness::InteractionValue::Text("glider".to_owned()),
        )]);
        assert_eq!(
            answer_text(
                "Which pattern?\nPick one.",
                std::slice::from_ref(&choice),
                harness::InteractionAction::Accept,
                &values,
                Some("Thanks"),
            ),
            "> Which pattern?\n> Pick one.\n\nGlider\n\nThanks"
        );
        let several = [
            choice,
            field(
                "wrap",
                Some("Wrap edges"),
                harness::InteractionFieldInput::Boolean,
            ),
        ];
        let mut both = values.clone();
        both.insert("wrap".to_owned(), harness::InteractionValue::Boolean(true));
        assert_eq!(
            answer_text(
                "Q",
                &several,
                harness::InteractionAction::Accept,
                &both,
                None
            ),
            "> Q\n\npattern: Glider\nWrap edges: yes"
        );
        assert_eq!(
            answer_text(
                "Q",
                &several,
                harness::InteractionAction::Decline,
                &Default::default(),
                None
            ),
            "> Q\n\nThe question was dismissed without an answer."
        );
    }
}
