use super::*;
use harness::{Attribution, ContextEntryInput, RunId, RunSource, SubmissionId};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Pending {
    pub run_id: RunId,
    pub submission_id: SubmissionId,
    pub input: Vec<ContextEntryInput>,
    pub requested_by: Option<Attribution>,
    pub tokens: Vec<String>,
}

/// JSON-RPC replies can arrive in either order. Keep the original run
/// active until the agent has acknowledged all injections into its prompt.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Ending {
    outcome: Terminal,
    deadline_ms: u64,
}

pub(super) fn remaining_ms(s: &Snapshot, now_ms: u64) -> Option<u64> {
    s.ending
        .as_ref()
        .map(|end| end.deadline_ms.saturating_sub(now_ms))
}

pub(super) async fn admit(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    pending: Pending,
) -> anyhow::Result<()> {
    if let Some(original) = s.steers.values_mut().find(|steer| {
        steer.run_id == pending.run_id && steer.submission_id == pending.submission_id
    }) {
        if original.input == pending.input {
            original.tokens.extend(pending.tokens);
        } else {
            reject(s, pending, duplicate_error());
        }
        return Ok(());
    }
    if !admissions::is_user_text(&pending.input) {
        reject(
            s,
            pending,
            api::AgentApiError::invalid_request("external ACP steering requires user text"),
        );
        return Ok(());
    }
    if s.ending.is_some()
        || s.active_run() != Some(pending.run_id.as_u64())
        || !s.progress.prompted
        || s.progress.cancel_at.is_some()
    {
        reject(
            s,
            pending,
            api::AgentApiError::rejected("this run is not accepting steering"),
        );
        return Ok(());
    }
    if !s.driver.supports_steering() {
        reject(
            s,
            pending,
            api::AgentApiError::new(
                api::AgentApiErrorKind::SessionCapabilityUnavailable,
                "the external agent does not support active-run steering",
            ),
        );
        return Ok(());
    }
    // Validate the encoded command against the environment's byte limit before
    // touching the live driver's request state. Payload bytes stay inside activities.
    let mut driver = s.driver.clone();
    let (request_id, command) = driver.steer().map_err(instance::generation_error)?;
    let request = crate::ExternalSteeringRequest {
        session_id: args.session_id.clone(),
        environment_id: args.environment_id.clone(),
        submission_id: pending.submission_id.clone(),
        run_id: pending.run_id,
        command: command.clone(),
        input: pending.input.clone(),
    };
    match ctx
        .execute_activity(
            WorkflowActivities::external_session_prepare_steering,
            request,
            crate::recovery_poll_activity_options(),
        )
        .await
    {
        Ok(crate::ExternalSteeringPreparation::Ready) => {}
        Ok(crate::ExternalSteeringPreparation::AlreadyDelivered) => return Ok(()),
        Ok(crate::ExternalSteeringPreparation::Rejected(error)) => {
            reject(s, pending, error);
            return Ok(());
        }
        Err(error) => {
            reject(
                s,
                pending,
                api::AgentApiError::internal(super::super::session::activity_failure_message(
                    &error,
                )),
            );
            return Ok(());
        }
    }
    s.driver = driver;
    let source = RunSource::Input {
        input: pending.input.clone(),
    };
    s.steers.insert(request_id, pending);
    instance::send(ctx, args, s, command, Some(source), None).await
}

fn duplicate_error() -> api::AgentApiError {
    api::AgentApiError::conflict("submission ID already belongs to different steering input")
}

fn reject(s: &mut Snapshot, pending: Pending, error: api::AgentApiError) {
    for token in pending.tokens {
        admissions::record_failure(
            s,
            Some(token),
            Some(pending.submission_id.clone()),
            error.clone(),
            None,
        );
    }
}

pub(super) fn interrupt(s: &mut Snapshot) {
    for (_, pending) in std::mem::take(&mut s.steers) {
        reject(
            s,
            pending,
            api::AgentApiError::internal(
                "The external agent stopped before acknowledging steering. Delivery is unknown.",
            ),
        );
    }
}

pub(super) async fn resolve(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    request_id: u64,
    rejection: Option<String>,
) -> anyhow::Result<()> {
    let pending = s
        .steers
        .remove(&request_id)
        .ok_or_else(|| instance::generation_error("unknown external steering request"))?;
    if let Some(reason) = rejection {
        reject(s, pending, api::AgentApiError::rejected(reason));
    } else {
        // The append is fenced on the current head, so the steering event takes
        // the next sequence, which is its steering id.
        let steering_seq = s.log.head.as_ref().map_or(1, |head| head.seq.as_u64() + 1);
        let run_id = pending.run_id.as_u64();
        append(
            ctx,
            args,
            s,
            vec![
                ExternalEvent::SteeringAccepted {
                    run_id,
                    input: pending.input.clone(),
                    submission_id: pending.submission_id,
                    requested_by: pending.requested_by,
                },
                ExternalEvent::InputCommitted {
                    run_id,
                    steering_seq: Some(steering_seq),
                    input: pending.input,
                },
            ],
        )
        .await?;
    }
    if s.steers.is_empty()
        && let Some(end) = s.ending.take()
    {
        finish_prompt(ctx, args, s, end.outcome).await?;
    }
    Ok(())
}

pub(super) async fn finish_prompt(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    outcome: Terminal,
) -> anyhow::Result<()> {
    if s.steers.is_empty() {
        let run = s
            .active_run()
            .ok_or_else(|| instance::generation_error("prompt completion without an active run"))?;
        return finish(ctx, args, s, run, outcome).await;
    }
    s.ending = Some(Ending {
        outcome,
        deadline_ms: now(ctx).saturating_add(millis(timing::STEER_ACK_GRACE)),
    });
    Ok(())
}

pub(super) fn terminal_or(s: &mut Snapshot, fallback: Terminal) -> Terminal {
    s.ending.take().map_or(fallback, |end| end.outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn losing_an_unacknowledged_steer_preserves_the_known_prompt_outcome() {
        let mut snapshot = Snapshot {
            steers: BTreeMap::from([(
                7,
                Pending {
                    run_id: RunId::new(2),
                    submission_id: SubmissionId::new("message"),
                    input: vec![],
                    requested_by: None,
                    tokens: vec!["caller".into(), "retry".into()],
                },
            )]),
            ending: Some(Ending {
                outcome: Terminal::Completed("end_turn".into()),
                deadline_ms: 500,
            }),
            ..Default::default()
        };
        snapshot = serde_json::from_slice(&serde_json::to_vec(&snapshot).unwrap()).unwrap();
        assert_eq!(remaining_ms(&snapshot, 490), Some(10));
        assert_eq!(remaining_ms(&snapshot, 510), Some(0));
        interrupt(&mut snapshot);
        assert!(snapshot.steers.is_empty());
        assert_eq!(snapshot.failures.len(), 2);
        for (failure, token) in snapshot.failures.iter().zip(["caller", "retry"]) {
            assert_eq!(failure.correlation_token.as_deref(), Some(token));
            assert_eq!(failure.api_error().kind, api::AgentApiErrorKind::Internal);
        }
        assert!(
            matches!(terminal_or(&mut snapshot, Terminal::Cancelled), Terminal::Completed(reason) if reason == "end_turn")
        );
        assert!(snapshot.ending.is_none());
    }
}
