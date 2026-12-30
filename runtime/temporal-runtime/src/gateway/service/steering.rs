use super::*;

pub(super) fn queued_source(
    params: &RunSteerParams,
    target: RunId,
) -> Result<Option<RunId>, AgentApiError> {
    let Some(id) = &params.queued_run_id else {
        if params.items.is_empty() {
            return Err(AgentApiError::invalid_request(
                "session/runs/steer requires input items or queuedRunId",
            ));
        }
        return Ok(None);
    };
    if !params.items.is_empty() || params.submission_id.is_some() || params.enqueue_if_finished {
        return Err(AgentApiError::invalid_request(
            "queuedRunId cannot be combined with items, submissionId or enqueueIfFinished",
        ));
    }
    let queued = parse_api_run_id(id)?;
    if queued == target {
        return Err(AgentApiError::invalid_request(
            "queuedRunId must differ from runId",
        ));
    }
    Ok(Some(queued))
}

pub(super) enum SteeringInput {
    Items(Vec<ContextEntryInput>),
    Queued(RunId),
}

impl SteeringInput {
    pub(super) fn command(
        &self,
        run_id: RunId,
        submission_id: &SubmissionId,
        requested_by: Option<harness::Attribution>,
    ) -> CoreAgentCommand {
        match self {
            Self::Queued(id) => CoreAgentCommand::SteerFromQueue {
                run_id,
                queued_run_id: *id,
                requested_by,
            },
            Self::Items(items) => CoreAgentCommand::RequestRunSteering {
                run_id,
                submission_id: submission_id.clone(),
                input: items.clone(),
                requested_by,
            },
        }
    }

    fn entries<'a>(
        &'a self,
        queued: &'a [harness::AcceptedRun],
    ) -> Result<&'a [ContextEntryInput], AgentApiError> {
        match self {
            Self::Items(items) => Ok(items),
            Self::Queued(id) => queued
                .iter()
                .find(|run| run.run_id == *id)
                .and_then(harness::AcceptedRun::steerable_input)
                .ok_or_else(|| {
                    AgentApiError::rejected(format!(
                        "run {} is not queued user input",
                        api_run_id(*id)
                    ))
                }),
        }
    }

    pub(super) fn pending_error(
        &self,
        target: RunId,
        submission_id: &SubmissionId,
    ) -> AgentApiError {
        match self {
            Self::Items(_) => workflow::steering_pending_error(target, submission_id),
            Self::Queued(id) => workflow::queued_steering_pending_error(target, *id),
        }
    }
}

/// A committed acceptance is the decision, even if cancellation later
/// discards the batch before its next model turn.
fn steering_receipt(
    event: &harness::CoreAgentEvent,
    target: RunId,
    submission_id: &SubmissionId,
    input: &SteeringInput,
) -> Result<(RunId, Option<harness::SteeringId>), AgentApiError> {
    use harness::{CoreAgentEvent::Run, RunEvent};

    match (event, input) {
        // The reserved key identifies the immutable queue entry even after both runs end.
        (
            Run(RunEvent::SteeringAccepted {
                run_id,
                steering_id,
                submission_id: key,
                ..
            }),
            SteeringInput::Queued(id),
        ) if *run_id == target
            && key == submission_id
            && key == &harness::queued_steering_submission_id(*id) =>
        {
            Ok((target, Some(*steering_id)))
        }
        (
            Run(RunEvent::SteeringAccepted {
                run_id,
                steering_id,
                input: accepted,
                ..
            }),
            SteeringInput::Items(items),
        ) if *run_id == target && accepted == items => Ok((target, Some(*steering_id))),
        (Run(RunEvent::Accepted(run)), SteeringInput::Items(items))
            if run.run_config.steering_target == Some(target)
                && matches!(&run.source, harness::RunSource::Input { input: accepted } if accepted == items)
                && run.notify_on_terminal.is_empty() =>
        {
            Ok((run.run_id, None))
        }
        _ => Err(duplicate_submission_error(submission_id)),
    }
}

impl GatewayAgentApi {
    pub(super) async fn steer_run_once(
        &self,
        params: RunSteerParams,
    ) -> Result<RunSteerResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_RUNS_STEER,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id.clone()).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let requested_run_id = parse_api_run_id(&params.run_id)?;
        let queued_run_id = queued_source(&params, requested_run_id)?;
        let submission_id = if let Some(queued_run_id) = queued_run_id {
            self.authorize_method(
                METHOD_SESSION_RUNS_CANCEL,
                Some(ResourceRef::Session(params.session_id.clone())),
            )
            .await?;
            harness::queued_steering_submission_id(queued_run_id)
        } else {
            match params.submission_id.clone() {
                Some(submission_id) => caller_submission_id(submission_id)?,
                None => self.allocate_submission_id(),
            }
        };
        let record = self.load_session_record(&session_id).await?;
        if record.engine == harness::storage::SessionEngine::External {
            return self
                .steer_external_run(
                    &record,
                    requested_run_id,
                    &params,
                    submission_id,
                    queued_run_id,
                )
                .await;
        }
        self.steer_native_run(
            record,
            requested_run_id,
            params,
            submission_id,
            queued_run_id,
        )
        .await
    }

    pub(super) async fn steer_native_run(
        &self,
        record: harness::storage::SessionRecord,
        target: RunId,
        params: RunSteerParams,
        submission_id: SubmissionId,
        queued_run_id: Option<RunId>,
    ) -> Result<RunSteerResponse, AgentApiError> {
        let session_id = record.session_id.clone();
        let input = match queued_run_id {
            Some(id) => SteeringInput::Queued(id),
            None => {
                SteeringInput::Items(run_input_from_api(self.store.as_ref(), &params.items).await?)
            }
        };
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        );
        let mut loaded = self.load_core_state(record).await?;
        let mut signal: Option<(String, Instant)> = None;
        loop {
            // A refusal may reflect a newer head than the one before the
            // signal. Read the log after querying the workflow.
            let status = if signal.is_some() {
                let status = self.query_status_optional(&session_id).await;
                loaded = self.load_session_state(&session_id).await?;
                status
            } else {
                Ok(None)
            };
            // Read the receipt AFTER observing the head. Once the named run is
            // terminal no later append can accept steering against it. Checking
            // in the opposite order could miss a steer committed just before close.
            if let Some(entry) = self
                .store
                .native_submission_event(&session_id, &submission_id)
                .await
                .map_err(map_session_store_error)?
            {
                let (run_id, steering_id) =
                    steering_receipt(&entry.event, target, &submission_id, &input)?;
                return Ok(RunSteerResponse {
                    steering_id: steering_id.map(api_steering_id),
                    run: self.project_run_summary_by_id(&session_id, run_id).await?,
                });
            }
            if loaded.state.lifecycle.status != CoreAgentStatus::Open {
                return Err(AgentApiError::rejected(format!(
                    "session is not open: {session_id}"
                )));
            }
            let runs = &loaded.state.runs;
            let terminal = runs.finished.iter().any(|run| run.run_id == target)
                || self.pruned_run_record(&loaded, target).await?.is_some();
            if let Some((token, started)) = &signal {
                if started.elapsed() > self.operation_timeout {
                    return Err(input.pending_error(target, &submission_id));
                }
                match status {
                    Ok(Some(status)) => workflow::check_steering_status(&status, token, terminal)?,
                    Ok(None) => {}
                    Err(error) if error.kind == AgentApiErrorKind::Internal => {
                        return Err(input.pending_error(target, &submission_id));
                    }
                    Err(error) => return Err(error),
                }
            }
            if terminal {
                if queued_run_id.is_some() || !params.enqueue_if_finished {
                    return Err(AgentApiError::rejected(format!(
                        "run is already terminal: {}",
                        params.run_id
                    )));
                }
                let response = self
                    .start_run_internal(
                        RunStartParams {
                            session_id: params.session_id,
                            source: RunStartSource::Input {
                                items: params.items,
                            },
                            submission_id: Some(submission_id.as_str().to_owned()),
                            config: None,
                            notify_on_terminal: None,
                        },
                        None,
                        Some(target),
                    )
                    .await?;
                return Ok(RunSteerResponse {
                    steering_id: None,
                    run: response.run,
                });
            }
            if signal.is_some() {
                store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
            } else {
                if runs.queued.iter().any(|run| run.run_id == target) {
                    return Err(AgentApiError::rejected(format!(
                        "run is queued and cannot be steered yet: {}",
                        params.run_id
                    )));
                }
                let active = runs
                    .active
                    .as_ref()
                    .filter(|run| run.run_id == target)
                    .ok_or_else(|| {
                        AgentApiError::not_found(format!("run not found: {}", params.run_id))
                    })?;
                if !matches!(active.status, RunStatus::Running | RunStatus::Parked) {
                    return Err(AgentApiError::rejected(format!(
                        "run is not accepting steering: {}",
                        params.run_id
                    )));
                }
                let entries = input.entries(&runs.queued)?;
                if let SteeringInput::Queued(id) = &input {
                    // Attribution lives on the immutable acceptance, not in
                    // queue snapshots. Don't repurpose controller deliveries.
                    let key = runs
                        .queued
                        .iter()
                        .find(|run| run.run_id == *id)
                        .and_then(|run| run.submission_id.as_ref())
                        .ok_or_else(|| {
                            AgentApiError::rejected("queued run has no user submission")
                        })?;
                    let original = self
                        .store
                        .native_submission_event(&session_id, key)
                        .await
                        .map_err(map_session_store_error)?;
                    if !matches!(original.map(|entry| entry.event),
                        Some(harness::CoreAgentEvent::Run(harness::RunEvent::Accepted(run)))
                            if run.run_id == *id && !run.requested_by.as_ref().is_some_and(harness::Attribution::is_own_work))
                    {
                        return Err(AgentApiError::rejected(
                            "queued run is not a user submission",
                        ));
                    }
                }
                if let Some(config) = &loaded.state.lifecycle.config {
                    let unprepared = active.needs_preparation();
                    let checked = async {
                        self.refuse_input_that_cannot_fit(config, &active.run_config, entries)
                            .await?;
                        // Once the run is prepared, the session knows what its model reads.
                        if unprepared {
                            self.refuse_unreadable_input(config, &active.run_config, entries)
                                .await?;
                        }
                        Ok::<_, AgentApiError>(())
                    };
                    if let Err(refusal) = checked.await {
                        if !unprepared {
                            return Err(refusal);
                        }
                        self.refuse_unless_config_is_newer(&loaded, &active.run_config, refusal)
                            .await?;
                    }
                }
                let command = input.command(target, &submission_id, self.requested_by()?);
                let token = self.submit_core_command(&session_id, command).await?;
                signal = Some((token, Instant::now()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::{AcceptedRunEvent, CoreAgentEvent, RunEvent, RunSource, SteeringId};

    fn input(text: &[u8]) -> Vec<ContextEntryInput> {
        vec![ContextEntryInput {
            kind: ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            content: harness::ContentRef::text(BlobRef::from_bytes(text)),
            origin: None,
            provenance_ref: None,
            preview: None,
            token_estimate: None,
        }]
    }

    #[test]
    fn queued_steering_requires_an_exclusive_source() {
        let target = RunId::new(1);
        let mut params: RunSteerParams = serde_json::from_value(serde_json::json!({
            "sessionId": "session", "runId": "run_1", "queuedRunId": "run_2"
        }))
        .unwrap();
        assert_eq!(queued_source(&params, target), Ok(Some(RunId::new(2))));
        let invalid = |params: &RunSteerParams| {
            assert_eq!(
                queued_source(params, target).unwrap_err().kind,
                AgentApiErrorKind::InvalidRequest
            )
        };
        params.enqueue_if_finished = true;
        invalid(&params);
        params.enqueue_if_finished = false;
        params.submission_id = Some("caller".into());
        invalid(&params);
        params.submission_id = None;
        params.queued_run_id = Some("run_1".into());
        invalid(&params);
        params.queued_run_id = Some("bad".into());
        invalid(&params);
        params.queued_run_id = None;
        invalid(&params);
        params.items.push(InputItem::Text {
            text: "hello".into(),
            origin: None,
            provenance_ref: None,
        });
        assert_eq!(queued_source(&params, target), Ok(None));
        params.queued_run_id = Some("run_2".into());
        invalid(&params);
    }

    #[test]
    fn fit_check_uses_the_named_queue_entry_with_its_original_refs() {
        let run = |n, text: &[u8]| harness::AcceptedRun {
            run_id: RunId::new(n),
            submission_id: None,
            source: RunSource::Input { input: input(text) },
            run_config: Default::default(),
            model_facts: Default::default(),
            prepare_at_start: false,
            config_revision: 0,
            first_seq: harness::EventSeq::new(n),
            accepted_at_ms: 0,
            notify_on_terminal: vec![],
        };
        let mut queued = [run(2, b"other"), run(3, b"original")];
        let source = SteeringInput::Queued(RunId::new(3));
        assert_eq!(source.entries(&queued).unwrap(), input(b"original"));
        assert!(source.entries(&queued[..1]).is_err());
        queued[1].submission_id = Some(SubmissionId::new("internal:delivery"));
        assert!(source.entries(&queued).is_err());
    }

    #[test]
    fn queued_receipt_identifies_both_runs_without_retained_input() {
        let target = RunId::new(1);
        let queued = RunId::new(2);
        let batch = SteeringId::new(3);
        let id = harness::queued_steering_submission_id(queued);
        assert_eq!(
            caller_submission_id(id.to_string()).unwrap_err().kind,
            AgentApiErrorKind::InvalidRequest
        );
        let event = CoreAgentEvent::Run(RunEvent::SteeringAccepted {
            run_id: target,
            steering_id: batch,
            submission_id: id.clone(),
            input: input(b"original"),
            requested_by: None,
        });
        let retry =
            |target, queued| steering_receipt(&event, target, &id, &SteeringInput::Queued(queued));
        assert_eq!(retry(target, queued), Ok((target, Some(batch))));
        assert!(retry(RunId::new(4), queued).is_err());
        assert!(retry(target, RunId::new(4)).is_err());

        let pending = SteeringInput::Queued(queued).pending_error(target, &id);
        assert_eq!(pending.kind, AgentApiErrorKind::OperationPending);
        assert_eq!(pending.submission_id, None);
        assert!(pending.message.contains("run_1") && pending.message.contains("run_2"));
    }

    #[test]
    fn steering_acceptance_survives_the_end_of_the_target_without_context_lookup() {
        let id = SubmissionId::new("delivery");
        let target = RunId::new(17);
        let batch = SteeringId::new(4);
        let event = CoreAgentEvent::Run(RunEvent::SteeringAccepted {
            run_id: target,
            steering_id: batch,
            submission_id: id.clone(),
            input: input(b"original"),
            requested_by: None,
        });
        let retry = |target, text: &[u8]| {
            steering_receipt(&event, target, &id, &SteeringInput::Items(input(text)))
        };
        assert_eq!(retry(target, b"original"), Ok((target, Some(batch))));
        assert_eq!(
            retry(target, b"changed"),
            Err(duplicate_submission_error(&id))
        );
        assert_eq!(
            retry(RunId::new(18), b"original"),
            Err(duplicate_submission_error(&id))
        );
    }

    #[test]
    fn only_a_fallback_for_the_same_target_and_input_can_answer_a_steer() {
        let id = SubmissionId::new("delivery");
        let target = RunId::new(17);
        let accepted = RunId::new(19);
        let admission = |steering_target, source| {
            CoreAgentEvent::Run(RunEvent::Accepted(AcceptedRunEvent {
                run_id: accepted,
                submission_id: Some(id.clone()),
                source,
                run_config: RunConfig {
                    steering_target,
                    ..Default::default()
                },
                model_facts: Default::default(),
                prepare_at_start: false,
                config_revision: 0,
                notify_on_terminal: vec![],
                requested_by: None,
            }))
        };
        let detached = admission(
            Some(target),
            RunSource::DetachedPromise {
                promise_id: harness::PromiseId::from_number(1),
                status: harness::PromiseStatus::Resolved,
                payload_ref: None,
                error_ref: None,
            },
        );
        assert_eq!(
            steering_receipt(&detached, target, &id, &SteeringInput::Items(vec![])),
            Err(duplicate_submission_error(&id))
        );
        let source = RunSource::Input {
            input: input(b"original"),
        };
        let event = admission(Some(target), source.clone());
        let retry = |event, target, text: &[u8]| {
            steering_receipt(event, target, &id, &SteeringInput::Items(input(text)))
        };
        assert_eq!(retry(&event, target, b"original"), Ok((accepted, None)));
        assert_eq!(
            retry(&event, target, b"changed"),
            Err(duplicate_submission_error(&id))
        );
        assert_eq!(
            retry(&event, RunId::new(18), b"original"),
            Err(duplicate_submission_error(&id))
        );
        assert_eq!(
            retry(&admission(None, source), target, b"original"),
            Err(duplicate_submission_error(&id))
        );
    }
}
