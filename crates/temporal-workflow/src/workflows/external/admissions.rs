use super::*;
use crate::AgentAdmissionFailureKind;
use harness::{ApprovalDecision, CoreAgentCommand, RunSource, SubmissionId};

pub(super) fn record_failure(
    s: &mut Snapshot,
    correlation_token: Option<String>,
    submission_id: Option<SubmissionId>,
    error: api::AgentApiError,
    rejection: Option<harness::CommandRejection>,
) {
    s.failures.push_back(AgentAdmissionFailure {
        message: error.message.clone(),
        preparation_error: Some(error),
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
        CoreAgentCommand::RequestRun(r) => {
            let input = r.source.input();
            if !is_user_text(input) {
                reject(
                    s,
                    r.submission_id,
                    api::AgentApiError::invalid_request("external ACP runs require user text"),
                );
                return Ok(());
            }
            let source = RunSource::Input {
                input: input.to_vec(),
            };
            if let Some(id) = &r.submission_id {
                let request = crate::ExternalSubmissionRequest {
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
                    .map_err(|e| {
                        anyhow::anyhow!(super::super::session::activity_failure_message(&e))
                    })?;
                if let Some(matches) = receipt {
                    if !matches {
                        reject(
                            s,
                            r.submission_id,
                            api::AgentApiError::conflict(
                                "submission ID already belongs to a different run input",
                            ),
                        );
                    }
                    return Ok(());
                }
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
            let accepted = append(
                ctx,
                args,
                s,
                vec![ExternalEvent::RunAccepted {
                    run_id,
                    submission_id: r.submission_id.clone(),
                    source: source.clone(),
                    requested_by: r.requested_by,
                    notify_on_terminal: r.notify_on_terminal.clone(),
                }],
            )
            .await;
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
                    run_id,
                    submission_id,
                    input,
                    requested_by,
                    tokens: token.into_iter().collect(),
                },
            )
            .await?;
        }
        CoreAgentCommand::CancelRun {
            run_id,
            requested_by,
        } => {
            let id = run_id.as_u64();
            if s.log.queued.iter().any(|r| r.id == id) {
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
                        instance::send(ctx, args, s, command, None, None).await?;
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
        CoreAgentCommand::DecideApproval(d) => {
            let key = d.approval_id.as_str();
            let Some(permission) = s
                .permissions
                .get(key)
                .filter(|_| s.active_run() == Some(d.run_id.as_u64()))
            else {
                reject(
                    s,
                    None,
                    api::AgentApiError::conflict("permission is no longer pending on this run"),
                );
                return Ok(());
            };
            let option = match one_time_option(permission, d.decision) {
                Ok(option) => option,
                Err(error) => {
                    reject(s, None, error);
                    return Ok(());
                }
            };
            let command = s
                .driver
                .decide(&permission.request_id, option.as_deref())
                .map_err(instance::generation_error)?;
            s.permissions.remove(key);
            append(
                ctx,
                args,
                s,
                vec![ExternalEvent::InteractionDecided {
                    run_id: d.run_id.as_u64(),
                    interaction_id: key.to_owned(),
                    option_id: option,
                    decision: d.decision,
                    note: d.note,
                    decided_by: d.decided_by,
                }],
            )
            .await?;
            instance::send(ctx, args, s, command, None, None).await?;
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
                "command requires the core session engine",
            ),
        ),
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
    decision: ApprovalDecision,
) -> Result<Option<String>, api::AgentApiError> {
    match decision {
        ApprovalDecision::Approved => permission.allow_once.clone().map(Some).ok_or_else(|| {
            api::AgentApiError::rejected("this permission does not offer one-time approval")
        }),
        ApprovalDecision::Rejected => Ok(permission.reject_once.clone()),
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
            one_time_option(&p.clone().into(), ApprovalDecision::Approved)
                .unwrap_err()
                .kind,
            api::AgentApiErrorKind::Rejected
        );
        assert_eq!(
            one_time_option(&p.clone().into(), ApprovalDecision::Rejected).unwrap(),
            None
        );
        p.options.push(AcpPermissionOption {
            kind: "allow_once".into(),
            name: "allow once".into(),
            option_id: "once".into(),
        });
        assert_eq!(
            one_time_option(&p.clone().into(), ApprovalDecision::Approved)
                .unwrap()
                .as_deref(),
            Some("once")
        );
    }
}
