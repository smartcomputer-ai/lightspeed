use super::*;
use crate::AgentAdmissionFailureKind;
use harness::{CoreAgentCommand, InteractionAction, RunId, RunSource, SubmissionId};

pub(super) fn record_failure(
    s: &mut Snapshot,
    correlation_token: Option<String>,
    submission_id: Option<SubmissionId>,
    error: api::AgentApiError,
    rejection: Option<harness::CommandRejection>,
) {
    s.failures.push_back(AgentAdmissionFailure {
        message: error.message.clone(),
        preparation_error: Some(Box::new(error)),
        submission_id,
        correlation_token,
        kind: AgentAdmissionFailureKind::RejectedCommand,
        rejection,
    });
    if s.failures.len() > MAX_RETAINED_SUMMARIES {
        s.failures.pop_front();
    }
}

pub(super) fn is_user_text(input: &[harness::ContextEntryInput]) -> bool {
    !input.is_empty()
        && input.iter().all(|entry| {
            matches!(
                entry.kind,
                harness::ContextEntryKind::Message {
                    role: harness::ContextMessageRole::User
                }
            ) && entry
                .content
                .media_type
                .as_deref()
                .is_none_or(|m| m.starts_with("text/"))
        })
}

pub(super) async fn admit(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    admission: AgentAdmission,
) -> anyhow::Result<()> {
    let token = admission.correlation_token;
    let reject = |s: &mut Snapshot, submission, error| {
        record_failure(s, token.clone(), submission, error, None)
    };
    match admission.command {
        CoreAgentCommand::UpsertContext {
            expected_revision: Some(observed_head),
            key,
            entry,
        } if is_agent_message(&key, &entry) => {
            if let Err(rejection) = s.log.check_agent_message_head(observed_head) {
                record_failure(
                    s,
                    token.clone(),
                    None,
                    api::AgentApiError::conflict(&rejection.message),
                    Some(rejection),
                );
                return Ok(());
            }
            append(
                ctx,
                args,
                s,
                vec![ExternalEvent::AgentMessageAccepted { key, entry }],
            )
            .await?;
        }
        CoreAgentCommand::RequestRun(request) => {
            admit_run(ctx, args, s, request, token, None).await?;
        }
        CoreAgentCommand::RequestRunSteering {
            run_id,
            submission_id,
            input,
            requested_by,
        } => {
            steering::admit(
                ctx,
                args,
                s,
                steering::Pending {
                    queued_run_id: None,
                    run_id,
                    submission_id,
                    input,
                    requested_by,
                    tokens: token.into_iter().collect(),
                    settlement: None,
                },
            )
            .await?;
        }
        CoreAgentCommand::SteerFromQueue {
            run_id,
            queued_run_id,
            requested_by,
        } => {
            match steering::Pending::from_queue(
                s,
                run_id,
                queued_run_id,
                requested_by,
                token.clone(),
            ) {
                Ok(pending) => steering::admit(ctx, args, s, pending).await?,
                Err(error) => reject(s, None, error),
            }
        }
        CoreAgentCommand::CancelRun {
            run_id,
            requested_by,
        } => {
            let id = run_id.as_u64();
            if steering::conversion_in_flight(s, run_id) {
                reject(
                    s,
                    None,
                    api::AgentApiError::conflict(
                        "queued run is awaiting acknowledgment of steering",
                    ),
                );
            } else if s.log.queued.iter().any(|r| r.id == id) {
                append(
                    ctx,
                    args,
                    s,
                    vec![ExternalEvent::CancellationRequested {
                        run_id: id,
                        requested_by,
                    }],
                )
                .await?;
                finish(ctx, args, s, id, Terminal::Cancelled).await?;
            } else if s.active_run() == Some(id)
                && s.progress.cancel_at.is_none()
                && s.ending.is_none()
            {
                let prompted = s.progress.prompted;
                s.progress.cancel_at = Some(now(ctx));
                append(
                    ctx,
                    args,
                    s,
                    vec![ExternalEvent::CancellationRequested {
                        run_id: id,
                        requested_by,
                    }],
                )
                .await?;
                if prompted {
                    let transition = s.driver.cancel().map_err(instance::generation_error)?;
                    instance::expire(ctx, args, s, transition.facts).await?;
                    for command in transition.commands {
                        instance::send(ctx, args, s, command, None, None, None).await?;
                    }
                } else {
                    instance::cancel_and_stop(ctx, args, s).await?;
                }
            }
        }
        CoreAgentCommand::ForceCancelRun { run_id } => {
            if s.active_run() == Some(run_id.as_u64()) {
                instance::cancel_and_stop(ctx, args, s).await?;
            }
        }
        CoreAgentCommand::RespondInteraction(d) => {
            respond(ctx, args, s, d, token).await?;
        }
        CoreAgentCommand::CloseSession { force } => {
            if !force && (s.log.active.is_some() || !s.log.queued.is_empty()) {
                reject(
                    s,
                    None,
                    api::AgentApiError::rejected("external session has active or queued work"),
                );
            } else {
                s.closing = true;
            }
        }
        _ => reject(
            s,
            None,
            api::AgentApiError::new(
                api::AgentApiErrorKind::SessionCapabilityUnavailable,
                "an external agent does not support this",
            ),
        ),
    }
    Ok(())
}

/// Validate and commit an ordinary run, with its interaction settlement when
/// the run carries a detached answer.
async fn admit_run(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    r: harness::RunRequestCommand,
    token: Option<String>,
    mut settlement: Option<ExternalEvent>,
) -> anyhow::Result<()> {
    let reject = |s: &mut Snapshot, submission, error| {
        record_failure(s, token.clone(), submission, error, None)
    };
    let harness::RunRequestSource::Input { input } = r.source;
    if !is_user_text(&input) {
        reject(
            s,
            r.submission_id,
            api::AgentApiError::invalid_request("external ACP runs require user text"),
        );
        return Ok(());
    }
    let source = RunSource::Input { input };
    if let Some(id) = &r.submission_id {
        let request = crate::ExternalSubmissionRequest {
            steering_target: r.run_config.steering_target,
            session_id: args.session_id.clone(),
            submission_id: id.clone(),
            source: source.clone(),
            notify: r.notify_on_terminal.clone(),
        };
        let receipt = ctx
            .execute_activity(
                WorkflowActivities::external_session_submission_matches,
                request,
                crate::activity_options(),
            )
            .await
            .map_err(|e| anyhow::anyhow!(super::super::session::activity_failure_message(&e)))?;
        if let Some(matches) = receipt {
            if !matches || settlement.is_some() {
                let message = if matches {
                    "submission ID already belongs to an accepted run"
                } else {
                    "submission ID already belongs to a different run input"
                };
                reject(s, r.submission_id, api::AgentApiError::conflict(message));
            }
            return Ok(());
        }
    }
    // External run IDs are contiguous. Only a terminal event removes an
    // admitted run from the queued and active sets.
    if let Some(target) = r.run_config.steering_target
        && (target.as_u64() == 0
            || target.as_u64() > s.log.next_run
            || s.log.run(target.as_u64()).is_some())
    {
        reject(
            s,
            r.submission_id,
            api::AgentApiError::rejected("steering target has not finished"),
        );
        return Ok(());
    }
    if let Some(reason) = &s.log.conversation_lost {
        let error = instance::conversation_lost_api_error(reason);
        reject(s, r.submission_id, error);
        return Ok(());
    }
    let run_id = s
        .log
        .next_run
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("run IDs exhausted"))?;
    if let Some(ExternalEvent::InteractionResponded { delivered_to, .. }) = &mut settlement {
        *delivered_to = Some(run_id);
    }
    let mut events = vec![ExternalEvent::RunAccepted {
        steering_target: r.run_config.steering_target,
        run_id,
        submission_id: r.submission_id.clone(),
        source,
        requested_by: r.requested_by,
        notify_on_terminal: r.notify_on_terminal,
    }];
    events.extend(settlement);
    let accepted = append(ctx, args, s, events).await;
    if let Err(error) = accepted {
        // If the assignment's cancellation reached the store first, no
        // run was committed. Only its admission is refused.
        if args.parent_session_id.is_some()
            && error.is::<super::super::session::StoreDataRejection>()
        {
            reject(
                s,
                r.submission_id,
                api::AgentApiError::rejected(error.to_string()),
            );
            return Ok(());
        }
        return Err(error);
    }
    Ok(())
}

fn is_agent_message(key: &harness::ContextEntryKey, entry: &harness::ContextEntryInput) -> bool {
    key.as_str().starts_with("runtime.agent_message.")
        && entry
            .origin
            .as_deref()
            .and_then(|origin| origin.strip_prefix("agent:"))
            .is_some_and(|id| harness::SessionId::try_new(id).is_ok())
        && matches!(
            entry.kind,
            harness::ContextEntryKind::Message {
                role: harness::ContextMessageRole::User
            }
        )
        && entry.content.media_type.as_deref() == Some("text/plain")
        && entry.content.provider_kind.is_none()
}

fn one_time_option(
    permission: &PendingPermission,
    action: InteractionAction,
) -> Result<Option<String>, api::AgentApiError> {
    match action {
        InteractionAction::Accept => permission.allow_once.clone().map(Some).ok_or_else(|| {
            api::AgentApiError::rejected("this permission does not offer one-time approval")
        }),
        InteractionAction::Decline => Ok(permission.reject_once.clone()),
    }
}

async fn respond(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    d: harness::InteractionResponseCommand,
    token: Option<String>,
) -> anyhow::Result<()> {
    let reject = |s: &mut Snapshot, error| record_failure(s, token.clone(), None, error, None);
    let key = d.interaction_id.as_str();
    let Some(open) = s.log.pending_interactions.get(key) else {
        reject(
            s,
            api::AgentApiError::conflict("the interaction is no longer open"),
        );
        return Ok(());
    };
    if let Err(error) = harness::validate_note(d.note.as_deref()) {
        reject(s, api::AgentApiError::invalid_request(error.to_string()));
        return Ok(());
    }
    let run_id = open.run_id;
    if !open.blocking {
        if let Err(message) =
            harness::validate_interaction_values(&open.fields, d.action, &d.values)
        {
            reject(s, api::AgentApiError::invalid_request(message));
            return Ok(());
        }
        return respond_detached(ctx, args, s, run_id, d, token).await;
    }

    if s.active_run() != Some(run_id) {
        reject(
            s,
            api::AgentApiError::conflict("the interaction's run is no longer active"),
        );
        return Ok(());
    }
    let Some(pending) = s.interactions.get(key) else {
        reject(
            s,
            api::AgentApiError::rejected("the agent no longer holds this interaction"),
        );
        return Ok(());
    };
    let fields = match pending {
        PendingInteraction::Permission(_) => &[][..],
        PendingInteraction::Form { fields, .. } => fields.as_slice(),
    };
    if let Err(message) = harness::validate_interaction_values(fields, d.action, &d.values) {
        reject(s, api::AgentApiError::invalid_request(message));
        return Ok(());
    }

    let (reply, option_id) = match pending {
        PendingInteraction::Permission(permission) => {
            let option_id = match one_time_option(permission, d.action) {
                Ok(option) => option,
                Err(error) => {
                    reject(s, error);
                    return Ok(());
                }
            };
            let reply = s
                .driver
                .decide(&permission.request_id, option_id.as_deref())
                .map_err(instance::generation_error)?;
            (reply, option_id)
        }
        PendingInteraction::Form {
            request_id,
            fields,
            notes,
        } => {
            let response = match d.action {
                InteractionAction::Accept => acp::AcpElicitationResponse::Accept {
                    content: instance::form_content(fields, notes, &d.values)?,
                },
                InteractionAction::Decline => acp::AcpElicitationResponse::Decline,
            };
            match s.driver.respond_elicitation(request_id, response) {
                Ok(command) => (command, None),
                Err(error) => {
                    reject(s, api::AgentApiError::invalid_request(error.to_string()));
                    return Ok(());
                }
            }
        }
    };
    s.interactions.remove(key);
    let settled = response_event(run_id, d, option_id, None, token);
    append(ctx, args, s, vec![settled]).await?;
    instance::send(ctx, args, s, reply, None, None, None).await
}

/// A detached form can outlive both its origin run and agent process. Its
/// response travels through Lightspeed-owned input, and settles with admission
/// of that input. An ACP accept could start a turn the controller cannot track.
async fn respond_detached(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    origin: u64,
    mut d: harness::InteractionResponseCommand,
    token: Option<String>,
) -> anyhow::Result<()> {
    if steering::interaction_in_flight(s, d.interaction_id.as_str()) {
        record_failure(
            s,
            token,
            None,
            api::AgentApiError::conflict("a response to the interaction is already in flight"),
            None,
        );
        return Ok(());
    }
    let mut delivery = d.delivery.take();
    // Reuse this attempt across both steering and ordinary run admission.
    if let Some(delivery) = &mut delivery
        && let Some(attempt) = s.answer_attempts.get(d.interaction_id.as_str())
    {
        delivery.submission_id =
            SubmissionId::new(format!("{}:{attempt}", delivery.submission_id.as_str()));
    }
    let action = d.action;
    let requested_by = d.responded_by.clone();
    let steering_run = s
        .active_run()
        .filter(|&run| delivery.is_some() && (action == InteractionAction::Accept || run == origin))
        .map(RunId::new)
        .filter(|&run| steering::can_steer(s, run));
    let settled = response_event(
        origin,
        d,
        None,
        steering_run.map(RunId::as_u64),
        token.clone(),
    );
    match (delivery, steering_run, action) {
        (Some(delivery), Some(run_id), _) => {
            steering::admit(
                ctx,
                args,
                s,
                steering::Pending {
                    queued_run_id: None,
                    run_id,
                    submission_id: delivery.submission_id,
                    input: delivery.input,
                    requested_by,
                    tokens: token.into_iter().collect(),
                    settlement: Some(settled),
                },
            )
            .await
        }
        (Some(delivery), None, InteractionAction::Accept) => {
            admit_run(
                ctx,
                args,
                s,
                harness::RunRequestCommand {
                    submission_id: Some(delivery.submission_id),
                    source: harness::RunRequestSource::Input {
                        input: delivery.input,
                    },
                    run_config: delivery.run_config,
                    model_facts: Default::default(),
                    prepare_at_start: false,
                    notify_on_terminal: Vec::new(),
                    requested_by,
                },
                token,
                Some(settled),
            )
            .await
        }
        (_, _, InteractionAction::Decline) => append(ctx, args, s, vec![settled]).await,
        (None, _, InteractionAction::Accept) => {
            record_failure(
                s,
                token,
                None,
                api::AgentApiError::invalid_request(
                    "an accepted question needs its delivery input",
                ),
                None,
            );
            Ok(())
        }
    }
}

fn response_event(
    run_id: u64,
    response: harness::InteractionResponseCommand,
    option_id: Option<String>,
    delivered_to: Option<u64>,
    correlation_token: Option<String>,
) -> ExternalEvent {
    ExternalEvent::InteractionResponded {
        run_id,
        interaction_id: response.interaction_id.as_str().to_owned(),
        action: response.action,
        option_id,
        values: response.values,
        note: response.note,
        responded_by: response.responded_by,
        delivered_to,
        correlation_token,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp::{AcpPermissionOption, AcpRequestId};
    #[test]
    fn one_time_decisions_never_select_permanent_permissions() {
        let mut p = AcpPermission {
            request_id: AcpRequestId::Number(4),
            tool_call_id: "tool".into(),
            title: None,
            options: vec![AcpPermissionOption {
                kind: "allow_always".into(),
                name: "always".into(),
                option_id: "permanent".into(),
            }],
        };
        assert_eq!(
            one_time_option(&p.clone().into(), InteractionAction::Accept)
                .unwrap_err()
                .kind,
            api::AgentApiErrorKind::Rejected
        );
        assert_eq!(
            one_time_option(&p.clone().into(), InteractionAction::Decline).unwrap(),
            None
        );
        p.options.push(AcpPermissionOption {
            kind: "allow_once".into(),
            name: "allow once".into(),
            option_id: "once".into(),
        });
        assert_eq!(
            one_time_option(&p.clone().into(), InteractionAction::Accept)
                .unwrap()
                .as_deref(),
            Some("once")
        );
    }
}
