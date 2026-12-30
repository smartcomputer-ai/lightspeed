use super::*;
use harness::{Attribution, ContextEntryInput, RunId, RunSource, SubmissionId};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Pending {
    pub run_id: RunId,
    /// The source remains queued until the driver confirms delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_run_id: Option<RunId>,
    pub submission_id: SubmissionId,
    pub input: Vec<ContextEntryInput>,
    pub requested_by: Option<Attribution>,
    pub tokens: Vec<String>,
    /// An interaction answer settles only when the agent acknowledges its input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) settlement: Option<ExternalEvent>,
}

// Match native queued steering eligibility. External runs retain attribution
// on the queue itself, including internal deliveries that look like user text.
fn queued_input(run: &harness::external::ExternalRunRecord) -> Option<&[ContextEntryInput]> {
    if run.cancellation_requested
        || run
            .requested_by
            .as_ref()
            .is_some_and(Attribution::is_own_work)
    {
        return None;
    }
    run.source
        .steerable_input(run.submission_id.as_ref(), &run.notify)
        .filter(|input| admissions::is_user_text(input))
}

impl Pending {
    pub(super) fn from_queue(
        s: &Snapshot,
        run_id: RunId,
        queued_run_id: RunId,
        requested_by: Option<Attribution>,
        token: Option<String>,
    ) -> Result<Self, api::AgentApiError> {
        let input = s
            .log
            .queued
            .iter()
            .find(|run| run.id == queued_run_id.as_u64())
            .and_then(queued_input)
            .ok_or_else(|| api::AgentApiError::rejected("run is not queued user text"))?;
        Ok(Self {
            run_id,
            queued_run_id: Some(queued_run_id),
            submission_id: harness::queued_steering_submission_id(queued_run_id),
            input: input.to_vec(),
            requested_by,
            tokens: token.into_iter().collect(),
            settlement: None,
        })
    }

    fn interaction_id(&self) -> Option<&str> {
        match self.settlement.as_ref() {
            Some(ExternalEvent::InteractionResponded { interaction_id, .. }) => {
                Some(interaction_id)
            }
            _ => None,
        }
    }

    fn can_coalesce_with(&self, retry: &Self) -> bool {
        self.run_id == retry.run_id
            && self.queued_run_id == retry.queued_run_id
            && self.settlement.is_none()
            && retry.settlement.is_none()
            && self.input == retry.input
    }

    fn committed_events(self, first_seq: u64) -> Vec<ExternalEvent> {
        let run_id = self.run_id.as_u64();
        let mut events = Vec::new();
        if let Some(source) = self.queued_run_id {
            events.push(ExternalEvent::CancellationRequested {
                run_id: source.as_u64(),
                requested_by: self.requested_by.clone(),
            });
            events.push(ExternalEvent::RunCancelled {
                run_id: source.as_u64(),
            });
        }
        let steering_seq = first_seq + events.len() as u64;
        events.extend([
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
        ]);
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

pub(super) fn conversion_in_flight(s: &Snapshot, run_id: RunId) -> bool {
    s.steers
        .values()
        .any(|pending| pending.queued_run_id == Some(run_id))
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

fn coalesce(s: &mut Snapshot, pending: Pending) -> Option<Pending> {
    if let Some(original) = s
        .steers
        .values_mut()
        .find(|steer| steer.submission_id == pending.submission_id)
    {
        if original.can_coalesce_with(&pending) {
            original.tokens.extend(pending.tokens);
        } else {
            reject_admission(s, pending, duplicate_error());
        }
        return None;
    }
    // A signal can race the first dispatch and arrive after its refusal.
    // Preserve the driver's answer for that caller too.
    if pending.queued_run_id.is_some()
        && let Some(failure) = s
            .failures
            .iter()
            .rev()
            .find(|f| f.submission_id.as_ref() == Some(&pending.submission_id))
    {
        let error = failure.api_error();
        reject(s, pending, error);
        return None;
    }
    Some(pending)
}

pub(super) async fn admit(
    ctx: &Context,
    args: &ExternalSessionArgs,
    s: &mut Snapshot,
    pending: Pending,
) -> anyhow::Result<()> {
    let Some(pending) = coalesce(s, pending) else {
        return Ok(());
    };
    if !admissions::is_user_text(&pending.input) {
        reject_admission(
            s,
            pending,
            api::AgentApiError::invalid_request("external ACP steering requires user text"),
        );
        return Ok(());
    }
    if pending.queued_run_id.is_none() && s.active_run() != Some(pending.run_id.as_u64()) {
        // Only a missed target can be reconsidered once its terminal event
        // is visible. Preserve other refusals even if it finishes meanwhile.
        let error = api::AgentApiError::rejected("this run is no longer active");
        for token in pending.tokens {
            admissions::record_failure(
                s,
                Some(token),
                Some(pending.submission_id.clone()),
                error.clone(),
                Some(harness::CommandRejection::new(
                    harness::CommandRejectionKind::MissingActiveRun,
                    &error.message,
                )),
            );
        }
        return Ok(());
    }
    if let Some(error) = steering_rejection(s, pending.run_id) {
        reject_admission(s, pending, error);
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
                reject_admission(
                    s,
                    pending,
                    api::AgentApiError::conflict("steering submission ID is already in use"),
                );
            }
            return Ok(());
        }
        Ok(crate::ExternalSteeringPreparation::Rejected(error)) => {
            reject_admission(s, pending, error);
            return Ok(());
        }
        Err(error) => {
            reject_admission(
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
    let submission_id = pending.submission_id.clone();
    s.steers.insert(request_id, pending);
    instance::send(
        ctx,
        args,
        s,
        command,
        Some(source),
        None,
        Some(submission_id),
    )
    .await
}

fn duplicate_error() -> api::AgentApiError {
    api::AgentApiError::conflict("submission ID already belongs to different steering input")
}

// A retry that finds a durable dispatch looks up its outcome by submission
// ID. A stale target or competing request must only fail its own caller.
fn reject_admission(s: &mut Snapshot, pending: Pending, error: api::AgentApiError) {
    if pending.queued_run_id.is_none() {
        return reject(s, pending, error);
    }
    for token in pending.tokens {
        admissions::record_failure(s, Some(token), None, error.clone(), None);
    }
}

fn reject(s: &mut Snapshot, pending: Pending, mut error: api::AgentApiError) {
    if error.kind == api::AgentApiErrorKind::OperationPending {
        error.submission_id = Some(pending.submission_id.as_str().to_owned());
    }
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
            api::AgentApiError::operation_pending(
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
        if let Some(id) = pending.interaction_id() {
            *s.answer_attempts.entry(id.to_owned()).or_default() += 1;
        }
        reject(s, pending, api::AgentApiError::rejected(reason));
    } else {
        // Source cancellation and steering share a single head-fenced append.
        // Eligibility excludes terminal notifications, so only the query
        // summary needs updating after the append.
        let cancelled = if let Some(source) = pending.queued_run_id {
            let run = s
                .log
                .queued
                .iter()
                .find(|run| run.id == source.as_u64())
                .ok_or_else(|| instance::generation_error("queued steering source disappeared"))?;
            Some(AgentFinishedRunSummary {
                run_id: run.id,
                submission_id: run.submission_id.clone(),
                status: RunStatus::Cancelled,
                output: None,
            })
        } else {
            None
        };
        let first_seq = s.log.head.as_ref().map_or(1, |head| head.seq.as_u64() + 1);
        append(ctx, args, s, pending.committed_events(first_seq)).await?;
        if let Some(summary) = cancelled {
            s.record_finished(summary);
        }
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

    fn queued_session() -> Snapshot {
        let mut s = Snapshot::default();
        let run = |id| harness::external::ExternalRunRecord {
            id,
            submission_id: Some(SubmissionId::new(format!("message-{id}"))),
            source: RunSource::Input {
                input: vec![ContextEntryInput {
                    origin: None,
                    kind: harness::ContextEntryKind::Message {
                        role: harness::ContextMessageRole::User,
                    },
                    content: harness::ContentRef::text(harness::BlobRef::from_bytes(b"follow-up")),
                    preview: None,
                    provenance_ref: None,
                    token_estimate: None,
                }],
            },
            requested_by: Some(Attribution::Local),
            notify: vec![],
            cancellation_requested: false,
        };
        s.log.active = Some(run(1));
        s.progress.prompted = true;
        s.log.queued.extend([run(2), run(3)]);
        s
    }

    fn conversion(s: &Snapshot, token: &str) -> Pending {
        Pending::from_queue(
            s,
            RunId::new(1),
            RunId::new(3),
            Some(Attribution::Local),
            Some(token.into()),
        )
        .unwrap()
    }

    #[test]
    fn queued_ack_cancels_only_its_source_and_links_the_committed_input() {
        let mut s = queued_session();
        let input = s.log.queued[1].source.input().to_vec();
        let submission = harness::queued_steering_submission_id(RunId::new(3));
        let pending = conversion(&s, "caller");
        assert_eq!(pending.submission_id, submission);
        assert_eq!(s.log.queued.len(), 2);

        let events = pending.committed_events(10);
        assert!(matches!(events.as_slice(), [
            ExternalEvent::CancellationRequested { run_id: 3, requested_by: Some(Attribution::Local) },
            ExternalEvent::RunCancelled { run_id: 3 },
            ExternalEvent::SteeringAccepted { run_id: 1, input: accepted, submission_id, .. },
            ExternalEvent::InputCommitted { run_id: 1, steering_seq: Some(12), input: committed },
        ] if accepted == &input && committed == &input && submission_id == &submission));
        for (seq, event) in (10..).zip(&events) {
            s.log.apply(
                &harness::SessionPosition {
                    seq: harness::EventSeq::new(seq),
                },
                event,
            );
        }
        assert_eq!(s.active_run(), Some(1));
        assert_eq!(s.log.queued.len(), 1);
        assert_eq!(s.log.queued[0].id, 2);
        assert!(Pending::from_queue(&s, RunId::new(1), RunId::new(3), None, None).is_err());
    }

    #[test]
    fn queued_retries_share_one_injection_and_rejection_releases_the_source() {
        let mut s = queued_session();
        let queue = s.log.queued.clone();
        let pending = conversion(&s, "first");
        s.steers.insert(7, pending);
        let mut s: Snapshot = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert!(conversion_in_flight(&s, RunId::new(3)));
        assert!(!conversion_in_flight(&s, RunId::new(2)));
        let retry = conversion(&s, "retry");
        assert!(coalesce(&mut s, retry).is_none());
        assert_eq!(s.steers[&7].tokens, ["first", "retry"]);
        let changed = Pending {
            run_id: RunId::new(2),
            ..conversion(&s, "changed")
        };
        assert!(coalesce(&mut s, changed).is_none());
        assert_eq!(
            s.failures[0].api_error().kind,
            api::AgentApiErrorKind::Conflict
        );
        assert!(s.failures[0].submission_id.is_none());
        let original = s.steers.remove(&7).unwrap();
        reject(&mut s, original, api::AgentApiError::rejected("refused"));
        assert!(!conversion_in_flight(&s, RunId::new(3)));
        assert_eq!(s.log.queued, queue);
        let late = conversion(&s, "late");
        assert!(coalesce(&mut s, late).is_none());
        assert_eq!(s.failures.len(), 4);
        for failure in s.failures.iter().skip(1) {
            assert_eq!(failure.api_error().kind, api::AgentApiErrorKind::Rejected);
        }
    }

    #[test]
    fn queued_steering_without_ack_leaves_the_original_queue_intact() {
        let mut s = queued_session();
        let queue = s.log.queued.clone();
        let pending = conversion(&s, "caller");
        let key = pending.submission_id.clone();
        s.steers.insert(7, pending);
        interrupt(&mut s);
        assert!(s.steers.is_empty());
        assert_eq!(s.log.queued, queue);
        assert_eq!(s.failures[0].submission_id.as_ref(), Some(&key));
        assert_eq!(
            s.failures[0].api_error().kind,
            api::AgentApiErrorKind::OperationPending
        );
    }

    #[test]
    fn queued_steering_requires_an_ordinary_queued_user_text_submission() {
        let s = queued_session();
        let source = &s.log.queued[1];
        assert!(Pending::from_queue(&s, RunId::new(2), RunId::new(1), None, None).is_err());
        assert!(steering_rejection(&s, RunId::new(2)).is_some());
        for key in [
            "internal:status",
            "detached_promise_1",
            "answer-interaction_1",
            "subagent_run_1",
            "bot-event-v1-1",
        ] {
            let mut run = source.clone();
            run.submission_id = Some(SubmissionId::new(key));
            assert!(queued_input(&run).is_none(), "{key}");
        }
        let mut run = source.clone();
        run.notify.push(harness::RunTerminalNotifyIntent {
            holder_workflow_id: "parent".into(),
            token: "child".into(),
        });
        assert!(queued_input(&run).is_none());
        let mut run = source.clone();
        run.requested_by = Some(Attribution::Internal {
            component: "controller".into(),
            cause: "status".into(),
        });
        assert!(queued_input(&run).is_none());
        let mut run = source.clone();
        run.cancellation_requested = true;
        assert!(queued_input(&run).is_none());
        let mut run = source.clone();
        let RunSource::Input { input } = &mut run.source else {
            unreachable!()
        };
        input[0].content.media_type = Some("image/png".into());
        assert!(queued_input(&run).is_none());
    }

    fn pending() -> Pending {
        Pending {
            run_id: RunId::new(2),
            queued_run_id: None,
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
        assert!(!message.can_coalesce_with(&Pending {
            run_id: RunId::new(3),
            ..pending()
        }));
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
        assert!(!snapshot.answer_attempts.contains_key(id));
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
            assert_eq!(
                failure.api_error().kind,
                api::AgentApiErrorKind::OperationPending
            );
        }
        assert!(
            matches!(terminal_or(&mut snapshot, Terminal::Cancelled), Terminal::Completed(reason) if reason == "end_turn")
        );
        assert!(snapshot.ending.is_none());
    }
}
