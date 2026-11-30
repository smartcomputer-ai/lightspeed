use super::*;
use harness::{Attribution, ContextEntryInput, RunId, RunSource, SubmissionId};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Pending {
    pub run_id: RunId,
    pub submission_id: SubmissionId,
    pub input: Vec<ContextEntryInput>,
    pub requested_by: Option<Attribution>,
    pub tokens: Vec<String>,
    /// An interaction answer settles only when the agent acknowledges its input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) settlement: Option<ExternalEvent>,
}

impl Pending {
    fn interaction_id(&self) -> Option<&str> {
        match self.settlement.as_ref() {
            Some(ExternalEvent::InteractionResponded { interaction_id, .. }) => {
                Some(interaction_id)
            }
            _ => None,
        }
    }

    fn can_coalesce_with(&self, retry: &Self) -> bool {
        self.settlement.is_none() && retry.settlement.is_none() && self.input == retry.input
    }

    fn committed_events(self, steering_seq: u64) -> Vec<ExternalEvent> {
        let run_id = self.run_id.as_u64();
        let mut events = vec![
            ExternalEvent::SteeringAccepted {
                run_id,
                input: self.input.clone(),
                submission_id: self.submission_id,
                requested_by: self.requested_by,
            },
            ExternalEvent::InputCommitted {
                run_id,
                steering_seq: Some(steering_seq),
                input: self.input,
            },
        ];
        events.extend(self.settlement);
        events
    }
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

pub(super) fn can_steer(s: &Snapshot, run_id: RunId) -> bool {
    steering_rejection(s, run_id).is_none()
}

pub(super) fn interaction_in_flight(s: &Snapshot, interaction_id: &str) -> bool {
    s.steers
        .values()
        .any(|pending| pending.interaction_id() == Some(interaction_id))
}

fn steering_rejection(s: &Snapshot, run_id: RunId) -> Option<api::AgentApiError> {
    if s.ending.is_some()
        || s.active_run() != Some(run_id.as_u64())
        || !s.progress.prompted
        || s.progress.cancel_at.is_some()
    {
        return Some(api::AgentApiError::rejected(
            "this run is not accepting steering",
        ));
    }
    if !s.driver.supports_steering() {
        return Some(api::AgentApiError::new(
            api::AgentApiErrorKind::SessionCapabilityUnavailable,
            "the external agent does not support active-run steering",
        ));
    }
    None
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
        if original.can_coalesce_with(&pending) {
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
    if let Some(error) = steering_rejection(s, pending.run_id) {
        reject(s, pending, error);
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
        Ok(crate::ExternalSteeringPreparation::AlreadyDelivered) => {
            if pending.settlement.is_some() {
                // An interaction response and its steering commit together. A
                // steering receipt alone cannot acknowledge this response.
                reject(
                    s,
                    pending,
                    api::AgentApiError::conflict("steering submission ID is already in use"),
                );
            }
            return Ok(());
        }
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
        append(ctx, args, s, pending.committed_events(steering_seq)).await?;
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
    use harness::external::ExternalPendingInteraction;

    fn pending() -> Pending {
        Pending {
            run_id: RunId::new(2),
            submission_id: SubmissionId::new("message"),
            input: vec![],
            requested_by: None,
            tokens: vec!["caller".into(), "retry".into()],
            settlement: None,
        }
    }

    fn answer() -> Pending {
        Pending {
            settlement: Some(ExternalEvent::InteractionResponded {
                run_id: 1,
                interaction_id: "interaction_1".into(),
                action: harness::InteractionAction::Accept,
                option_id: None,
                values: Default::default(),
                note: None,
                responded_by: None,
                delivered_to: Some(2),
                correlation_token: Some("caller".into()),
            }),
            ..pending()
        }
    }

    #[test]
    fn an_acknowledged_answer_commits_steering_input_before_settling_its_origin() {
        let answer = answer();
        let settlement = answer.settlement.clone().unwrap();
        let events = answer.committed_events(12);
        assert!(matches!(
            events.as_slice(),
            [ExternalEvent::SteeringAccepted { run_id: 2, .. },
             ExternalEvent::InputCommitted { run_id: 2, steering_seq: Some(12), .. },
             actual] if actual == &settlement
        ));
        assert_eq!(pending().committed_events(12).len(), 2);
    }

    #[test]
    fn an_answer_cannot_coalesce_with_another_pending_steer() {
        let message = pending();
        let answer = answer();
        assert_eq!(message.submission_id, answer.submission_id);
        assert_eq!(message.input, answer.input);
        assert!(message.can_coalesce_with(&message));
        assert!(!message.can_coalesce_with(&answer));
        assert!(!answer.can_coalesce_with(&message));
        assert!(!answer.can_coalesce_with(&answer));
    }

    #[test]
    fn losing_an_unacknowledged_answer_leaves_its_interaction_open() {
        let id = "interaction_1";
        let mut snapshot = Snapshot {
            steers: BTreeMap::from([(7, answer())]),
            ..Default::default()
        };
        snapshot.log.pending_interactions.insert(
            id.to_owned(),
            ExternalPendingInteraction {
                run_id: 1,
                blocking: false,
                fields: Vec::new(),
            },
        );
        snapshot = serde_json::from_slice(&serde_json::to_vec(&snapshot).unwrap()).unwrap();
        assert!(interaction_in_flight(&snapshot, id));
        interrupt(&mut snapshot);
        assert!(!interaction_in_flight(&snapshot, id));
        assert!(snapshot.log.pending_interactions.contains_key(id));
        assert_eq!(snapshot.failures.len(), 2);
        assert_eq!(
            snapshot.failures[0].correlation_token.as_deref(),
            Some("caller")
        );
    }

    #[test]
    fn losing_an_unacknowledged_steer_preserves_the_known_prompt_outcome() {
        let mut snapshot = Snapshot {
            steers: BTreeMap::from([(7, pending())]),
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
