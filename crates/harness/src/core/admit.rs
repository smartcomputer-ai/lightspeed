//! Core command admission for external session requests.

use crate::{
    CommandError, CommandRejection, CommandRejectionKind, ContextEntrySource, ContextEvent,
    CoreAgentCommand, CoreAgentEvent, CoreAgentEventProposal, CoreAgentJoins,
    CoreAgentLifecycleEvent, CoreAgentState, CoreAgentStatus, DomainError, InteractionContinuation,
    InteractionEvent, PromiseEvent, PromiseResolution, RunEvent, RunRequestSource, RunSource,
    RunStatus, ToolConfigEvent, WorkflowToolConfigEvent,
    core::components::{
        config::{validate_config_update_for_state, validate_run_config_for_state},
        context::{
            compaction_abandoned_proposal, entries_applied_proposal, missing_steering_entries_after,
        },
        interaction::open_interaction_expirations,
        tooling::{open_tool_group_closing_entries, validate_tool_map},
    },
};

pub fn admit_command(
    state: &CoreAgentState,
    command: CoreAgentCommand,
    observed_at_ms: u64,
) -> Result<Vec<CoreAgentEventProposal>, CommandError> {
    match command {
        CoreAgentCommand::OpenCodeToolScope { scope } => {
            crate::open_code_tool_scope_proposals(state, scope)
                .map_err(command_rejection_from_domain)
        }
        CoreAgentCommand::AdmitCodeToolCall { call } => {
            crate::admit_code_tool_call_proposals(state, call)
                .map_err(command_rejection_from_domain)
        }
        CoreAgentCommand::CompleteCodeToolCall { origin, result } => {
            crate::complete_code_tool_call_proposals(state, origin, result)
                .map_err(command_rejection_from_domain)
        }
        CoreAgentCommand::DeferCodeToolCall { origin, spec } => {
            crate::defer_code_tool_call_proposals(state, origin, spec)
                .map_err(command_rejection_from_domain)
        }
        CoreAgentCommand::ResumeCodeToolCall {
            origin,
            result,
            claim_observed_at_ms,
        } => crate::resume_code_tool_call_proposals(
            state,
            origin,
            result,
            claim_observed_at_ms,
            observed_at_ms,
        )
        .map_err(command_rejection_from_domain),
        CoreAgentCommand::CloseCodeToolScope { execution_id } => {
            crate::close_code_tool_scope_proposals(state, execution_id)
                .map_err(command_rejection_from_domain)
        }
        CoreAgentCommand::OpenSession { config } => {
            if state.lifecycle.status != CoreAgentStatus::New {
                return reject(
                    CommandRejectionKind::SessionLifecycle,
                    "session can only be opened from new state",
                );
            }
            config.validate().map_err(command_rejection_from_domain)?;
            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::Opened { config }),
            )])
        }
        CoreAgentCommand::OpenDeclaredSession {
            config,
            session_universe_id,
            workflow_tools,
        } => {
            if state.lifecycle.status != CoreAgentStatus::New {
                return reject(
                    CommandRejectionKind::SessionLifecycle,
                    "session can only be opened from new state",
                );
            }
            config.validate().map_err(command_rejection_from_domain)?;
            let admitted = workflow_tools
                .admit(session_universe_id)
                .map_err(command_rejection_from_domain)?;
            Ok(vec![
                CoreAgentEventProposal::new(
                    CoreAgentJoins::default(),
                    CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::Opened { config }),
                ),
                CoreAgentEventProposal::new(
                    CoreAgentJoins::default(),
                    CoreAgentEvent::WorkflowToolConfig(
                        WorkflowToolConfigEvent::DeclaredBindingsAdmitted {
                            session_universe_id: admitted.session_universe_id,
                            declaration_version: admitted.version,
                            lifecycle_controller: admitted.lifecycle_controller,
                            creation_fingerprint: admitted.creation_fingerprint,
                            bindings: admitted.bindings,
                        },
                    ),
                ),
            ])
        }
        CoreAgentCommand::AdmitSystemWorkflowTool {
            session_universe_id,
            declaration,
        } => {
            require_open(state)?;
            let binding = crate::WorkflowToolBinding::admit(
                session_universe_id,
                declaration.definition,
                declaration.target,
                declaration.completion,
            )
            .map_err(command_rejection_from_domain)?;
            let tool_id = &binding.definition.workflow_tool_id;
            if let Some(existing) = state.workflow_tools.bindings.get(tool_id) {
                if existing == &binding && state.workflow_tools.system_binding_ids.contains(tool_id)
                {
                    return Ok(Vec::new());
                }
                return reject(
                    CommandRejectionKind::Invalid,
                    format!(
                        "system workflow tool {tool_id} conflicts with an existing immutable binding"
                    ),
                );
            }
            if let Some(existing) = state
                .workflow_tools
                .bindings
                .values()
                .find(|existing| existing.definition.tool.id == binding.definition.tool.id)
            {
                return reject(
                    CommandRejectionKind::Invalid,
                    format!(
                        "system workflow tool {tool_id} name {} collides with workflow tool {}",
                        binding.definition.tool.id, existing.definition.workflow_tool_id
                    ),
                );
            }
            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::WorkflowToolConfig(
                    WorkflowToolConfigEvent::SystemBindingAdmitted {
                        binding: Box::new(binding),
                    },
                ),
            )])
        }
        CoreAgentCommand::ReplaceSessionConfig {
            expected_revision,
            mut config,
        } => {
            require_open(state)?;
            require_no_active_or_queued_work(
                state,
                "session config can only change while no run or compaction is active or queued",
            )?;
            if let Some(expected_revision) = expected_revision {
                let actual_revision = state.lifecycle.config_revision;
                if expected_revision != actual_revision {
                    return reject(
                        CommandRejectionKind::RevisionConflict,
                        format!(
                            "expected config revision {}, got {}",
                            expected_revision, actual_revision
                        ),
                    );
                }
            }
            let current = state.lifecycle.config.as_ref().ok_or_else(|| {
                CommandError::Domain(DomainError::InvariantViolation(
                    "open session is missing config".to_owned(),
                ))
            })?;
            keep_written_standalone_compaction(&mut config, current);
            validate_config_update_for_state(state, &config)
                .map_err(command_rejection_from_domain)?;
            if &config == current {
                // Replacing with the identical document is an idempotent
                // no-op; the revision stays untouched.
                return Ok(Vec::new());
            }
            let revision = state
                .lifecycle
                .config_revision
                .checked_add(1)
                .ok_or_else(|| {
                    CommandError::Domain(DomainError::InvariantViolation(
                        "config revision exhausted".to_owned(),
                    ))
                })?;
            // The attachment list is the allowed set: an active environment
            // the new document no longer attaches is cleared in the same
            // batch so no batch runs against an unlisted machine. A pointer
            // that ends up empty is then filled when the document names a new
            // default, since choosing one is a deliberate act. An unchanged
            // default does not undo an explicit deactivation during an
            // unrelated configuration edit.
            let default_id = |config: &crate::SessionConfig| {
                config
                    .features
                    .environments
                    .as_ref()
                    .and_then(|environments| environments.default_attachment())
                    .map(|attachment| attachment.environment_id.clone())
            };
            let active = state.environment.active_environment_id.as_ref();
            let clears_active = active.is_some_and(|active| {
                !config
                    .features
                    .environments
                    .as_ref()
                    .is_some_and(|environments| environments.is_attached(active.as_str()))
            });
            let fills_with = default_id(&config)
                .filter(|_| {
                    default_id(&config) != default_id(current)
                        && (active.is_none() || clears_active)
                })
                .map(crate::EnvironmentId::new);
            let mut proposals = vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::ConfigChanged {
                    config,
                    revision,
                }),
            )];
            if clears_active {
                proposals.push(CoreAgentEventProposal::new(
                    CoreAgentJoins::default(),
                    CoreAgentEvent::Environment(crate::EnvironmentEvent::ActiveEnvironmentCleared),
                ));
            }
            if let Some(environment_id) = fills_with {
                proposals.push(CoreAgentEventProposal::new(
                    CoreAgentJoins::default(),
                    CoreAgentEvent::Environment(crate::EnvironmentEvent::ActiveEnvironmentSet {
                        environment_id,
                    }),
                ));
            }
            Ok(proposals)
        }
        CoreAgentCommand::RequestRun(request) => {
            // Duplicate detection precedes every other check so a retried
            // submission resolves idempotently even when session state has
            // moved on (e.g. the original run completed or the session is
            // compacting).
            if let Some(submission_id) = request.submission_id.as_ref() {
                validate_caller_submission(submission_id)?;
                use crate::core::components::run::{
                    SubmissionMatch, match_existing_run_submission,
                };
                match match_existing_run_submission(
                    state,
                    submission_id,
                    &request.source,
                    &request.run_config,
                    &request.notify_on_terminal,
                ) {
                    Some(SubmissionMatch::Identical) => return Ok(Vec::new()),
                    Some(SubmissionMatch::Different) => {
                        return reject(
                            CommandRejectionKind::DuplicateSubmission,
                            format!(
                                "submission id {submission_id} was already used by a run \
                                     with different input, run config, or terminal notification"
                            ),
                        );
                    }
                    None => {}
                }
            }
            require_open(state)?;
            require_no_pending_compaction(
                state,
                "run cannot be requested while context compaction is pending",
            )?;
            let RunRequestSource::Input { input } = request.source;
            validate_run_input(state, &request.run_config, &request.model_facts, &input)?;
            let next_run_id = next_run_id(state.id_cursors.last_run_id)?;
            let source = RunSource::Input { input };
            let joins = CoreAgentJoins {
                submission_id: request.submission_id.clone(),
                run_id: Some(next_run_id),
                ..CoreAgentJoins::default()
            };
            Ok(vec![CoreAgentEventProposal::new(
                joins,
                CoreAgentEvent::Run(RunEvent::Accepted(crate::AcceptedRunEvent {
                    run_id: next_run_id,
                    submission_id: request.submission_id,
                    source,
                    run_config: request.run_config,
                    model_facts: request.model_facts,
                    config_revision: state.lifecycle.config_revision,
                    notify_on_terminal: request.notify_on_terminal,
                    requested_by: request.requested_by,
                })),
            )])
        }
        CoreAgentCommand::UpsertContext {
            expected_revision,
            key,
            entry,
        } => {
            require_open(state)?;
            require_no_pending_compaction(
                state,
                "context cannot be edited while context compaction is pending",
            )?;
            crate::core::components::context::validate_external_context_edit(&key, &entry)
                .map_err(command_rejection_from_domain)?;
            validate_expected_context_revision(state, expected_revision)?;
            if crate::core::components::context::context_upsert_is_noop(state, &key, &entry) {
                return Ok(Vec::new());
            }
            if let Some(replacement) =
                crate::core::components::context::catalog_metadata_replacement(state, &key, &entry)
            {
                return Ok(vec![CoreAgentEventProposal::new(
                    CoreAgentJoins::default(),
                    CoreAgentEvent::Context(ContextEvent::EntriesReplaced {
                        base_revision: state.context.revision,
                        entries: vec![replacement],
                    }),
                )]);
            }
            let entries = crate::core::components::context::context_entries_from_inputs(
                state,
                vec![(Some(key), ContextEntrySource::ContextEdit, entry)],
            )
            .map_err(CommandError::Domain)?;
            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Context(ContextEvent::entries_applied(
                    state.context.revision,
                    entries,
                )),
            )])
        }
        CoreAgentCommand::ReplaceContextPrefix {
            expected_revision,
            key_prefix,
            entries,
        } => {
            require_open(state)?;
            require_no_pending_compaction(
                state,
                "context cannot be edited while context compaction is pending",
            )?;
            crate::core::components::context::validate_external_context_prefix_replacement(
                &key_prefix,
                &entries,
            )
            .map_err(command_rejection_from_domain)?;
            validate_expected_context_revision(state, expected_revision)?;
            if crate::core::components::context::context_prefix_replacement_is_noop(
                state,
                &key_prefix,
                &entries,
            ) {
                return Ok(Vec::new());
            }
            let entries = crate::core::components::context::context_entries_from_inputs(
                state,
                entries
                    .into_iter()
                    .map(|(key, entry)| (Some(key), ContextEntrySource::ContextEdit, entry))
                    .collect(),
            )
            .map_err(CommandError::Domain)?;
            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Context(ContextEvent::KeyPrefixReplaced {
                    base_revision: state.context.revision,
                    key_prefix,
                    entries,
                }),
            )])
        }
        CoreAgentCommand::RemoveContext {
            expected_revision,
            key,
        } => {
            require_open(state)?;
            require_no_pending_compaction(
                state,
                "context cannot be edited while context compaction is pending",
            )?;
            crate::core::components::context::validate_external_context_key(&key)
                .map_err(command_rejection_from_domain)?;
            validate_expected_context_revision(state, expected_revision)?;
            crate::core::components::context::validate_context_key_exists(state, &key)
                .map_err(unknown_reference_rejection_from_domain)?;
            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Context(ContextEvent::KeysRemoved {
                    base_revision: state.context.revision,
                    keys: vec![key],
                }),
            )])
        }
        CoreAgentCommand::ReplaceContextEntries {
            expected_revision,
            entries,
        } => {
            require_open(state)?;
            require_no_pending_compaction(
                state,
                "context cannot be edited while context compaction is pending",
            )?;
            if state.runs.active.is_some() {
                return reject(
                    CommandRejectionKind::ActiveWork,
                    "context entries cannot be replaced while a run is active",
                );
            }
            validate_expected_context_revision(state, expected_revision)?;
            let mut replaced = Vec::new();
            for (entry_id, input) in entries {
                let Some(entry) =
                    crate::core::components::context::replacement_entry(state, entry_id, input)
                else {
                    continue;
                };
                if crate::core::components::context::entry_by_id(state, entry_id) == Some(&entry) {
                    continue;
                }
                crate::core::components::context::validate_entry_replacement(state, &entry)
                    .map_err(command_rejection_from_domain)?;
                replaced.push(entry);
            }
            if replaced.is_empty() {
                return Ok(Vec::new());
            }
            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Context(ContextEvent::EntriesReplaced {
                    base_revision: state.context.revision,
                    entries: replaced,
                }),
            )])
        }
        CoreAgentCommand::CompactContext => {
            require_open(state)?;
            if state.context.compaction.is_pending() || state.context.compaction.is_queued() {
                return reject(
                    CommandRejectionKind::ActiveWork,
                    "context compaction is already pending",
                );
            }
            if crate::core::components::context::standalone_prefix_ids(state).is_empty() {
                return reject(
                    CommandRejectionKind::Refused,
                    "no older compactable context is available",
                );
            }
            Ok(vec![
                crate::core::components::context::manual_compaction_requested_proposal(state),
            ])
        }
        CoreAgentCommand::CloseSession { force } => {
            if force && state.lifecycle.status == crate::CoreAgentStatus::Closed {
                // Force-close is a recovery surface; retrying against an
                // already-closed session is an idempotent no-op.
                return Ok(Vec::new());
            }
            require_open(state)?;
            if !force
                && (state.runs.active.is_some()
                    || !state.runs.queued.is_empty()
                    || state.context.compaction.is_pending()
                    || state.context.compaction.is_queued()
                    || state
                        .promises
                        .pending()
                        .any(|promise| matches!(promise.scope, crate::PromiseScope::Session)))
            {
                return reject(
                    CommandRejectionKind::ActiveWork,
                    "session cannot close with active work",
                );
            }
            let mut proposals = Vec::new();
            if force {
                // A closed session never compacts, so a request still open would
                // stay open for good. Nothing else in this append reads the revision.
                if state.context.compaction.is_pending() || state.context.compaction.is_queued() {
                    proposals.push(compaction_abandoned_proposal(state));
                }
                if let Some(active_run) = state.runs.active.as_ref() {
                    proposals.extend(open_interaction_expirations(active_run));
                    proposals.push(CoreAgentEventProposal::new(
                        CoreAgentJoins {
                            run_id: Some(active_run.run_id),
                            ..CoreAgentJoins::default()
                        },
                        CoreAgentEvent::Run(RunEvent::ForceCancelled {
                            run_id: active_run.run_id,
                        }),
                    ));
                }
                for queued in &state.runs.queued {
                    proposals.push(queued_cancellation(queued.run_id, None));
                }
                for promise in state
                    .promises
                    .pending()
                    .filter(|promise| matches!(promise.scope, crate::PromiseScope::Session))
                {
                    proposals.push(CoreAgentEventProposal::new(
                        CoreAgentJoins::default(),
                        CoreAgentEvent::Promise(PromiseEvent::Cancelled {
                            promise_id: promise.promise_id.clone(),
                        }),
                    ));
                }
            }
            proposals.push(CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::Closed),
            ));
            Ok(proposals)
        }
        CoreAgentCommand::RequestRunSteering {
            run_id,
            submission_id,
            input,
            requested_by,
        } => {
            validate_caller_submission(&submission_id)?;
            require_open(state)?;
            let active_run = steering_target(state, run_id)?;
            if let Some(existing) = active_run.steering_for_submission(&submission_id) {
                if existing.input == input {
                    return Ok(Vec::new());
                }
                return reject(
                    CommandRejectionKind::DuplicateSubmission,
                    format!(
                        "submission id {submission_id} was already used with different steering input"
                    ),
                );
            }
            Ok(vec![steering_proposal(
                state,
                active_run,
                submission_id,
                input,
                requested_by,
            )?])
        }
        CoreAgentCommand::SteerFromQueue {
            run_id,
            queued_run_id,
            requested_by,
        } => {
            require_open(state)?;
            let submission_id = crate::queued_steering_submission_id(queued_run_id);
            let queued = state
                .runs
                .queued
                .iter()
                .find(|queued| queued.run_id == queued_run_id);
            if let Some(active) = state.runs.active.as_ref()
                && active.steering_for_submission(&submission_id).is_some()
            {
                if active.run_id == run_id && queued.is_none() {
                    return Ok(Vec::new());
                }
                return reject(
                    CommandRejectionKind::DuplicateSubmission,
                    format!("queued run {queued_run_id} already has a steering receipt"),
                );
            }
            let Some(queued) = queued else {
                return reject(
                    CommandRejectionKind::UnknownReference,
                    format!("run {queued_run_id} is no longer queued"),
                );
            };
            let active_run = steering_target(state, run_id)?;
            let Some(input) = queued.steerable_input() else {
                return reject(
                    CommandRejectionKind::Invalid,
                    format!("run {queued_run_id} is not ordinary queued user input"),
                );
            };
            // Validate against the active model before proposing either event.
            let steering = steering_proposal(
                state,
                active_run,
                submission_id,
                input.to_vec(),
                requested_by.clone(),
            )?;
            Ok(vec![
                queued_cancellation(queued_run_id, requested_by),
                steering,
            ])
        }
        CoreAgentCommand::CancelRun {
            run_id,
            requested_by,
        } => {
            require_open(state)?;
            if let Some(active_run) = state.runs.active.as_ref()
                && active_run.run_id == run_id
            {
                if active_run.status == RunStatus::Cancelling {
                    return Ok(Vec::new());
                }
                if matches!(active_run.status, RunStatus::Running | RunStatus::Parked) {
                    let mut proposals = vec![CoreAgentEventProposal::new(
                        CoreAgentJoins {
                            run_id: Some(active_run.run_id),
                            ..CoreAgentJoins::default()
                        },
                        CoreAgentEvent::Run(RunEvent::CancellationRequested {
                            run_id: active_run.run_id,
                            requested_by,
                        }),
                    )];
                    proposals.extend(open_interaction_expirations(active_run));
                    return Ok(proposals);
                }
                return Ok(Vec::new());
            }
            if state
                .runs
                .queued
                .iter()
                .any(|queued| queued.run_id == run_id)
            {
                return Ok(vec![queued_cancellation(run_id, requested_by)]);
            }
            Ok(Vec::new())
        }
        CoreAgentCommand::RespondInteraction(command) => {
            admit_interaction_response(state, command, observed_at_ms)
        }
        CoreAgentCommand::ResolvePromise {
            promise_id,
            resolution,
        } => {
            let Some(promise) = state.promises.promises.get(&promise_id) else {
                // State keeps only recent terminal promises, so an old id settled long
                // ago and this delivery is as late as one for a terminal promise.
                if crate::core::components::promise::promise_was_pruned(state, &promise_id) {
                    return Ok(Vec::new());
                }
                return reject(
                    CommandRejectionKind::UnknownReference,
                    format!("unknown promise {promise_id}"),
                );
            };
            if promise.status.is_terminal() {
                // First writer won; later deliveries are idempotent no-ops.
                return Ok(Vec::new());
            }
            let event = match resolution {
                PromiseResolution::Resolved { payload_ref } => PromiseEvent::Resolved {
                    promise_id,
                    payload_ref,
                },
                PromiseResolution::Failed { error_ref } => PromiseEvent::Failed {
                    promise_id,
                    error_ref,
                },
                PromiseResolution::Cancelled => PromiseEvent::Cancelled { promise_id },
            };
            let mut proposals = Vec::new();
            push_settlement(state, promise, event, &mut proposals)?;
            Ok(proposals)
        }
        CoreAgentCommand::PrepareDetachedRun {
            run_id,
            input,
            model_facts,
        } => {
            require_open(state)?;
            let Some(run) = state
                .runs
                .active
                .as_ref()
                .filter(|run| run.run_id == run_id && run.needs_preparation())
            else {
                return reject(
                    CommandRejectionKind::Conflict,
                    format!("run {run_id} is not awaiting preparation"),
                );
            };
            validate_run_input(state, &run.run_config, &model_facts, &input)?;
            for batch in &run.steering {
                refuse_unreadable_input(
                    &model_facts,
                    &run_model(state, &run.run_config)?.model,
                    &batch.input,
                )?;
            }
            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins {
                    run_id: Some(run_id),
                    ..Default::default()
                },
                CoreAgentEvent::Run(RunEvent::Prepared {
                    run_id,
                    input,
                    model_facts,
                }),
            )])
        }
        CoreAgentCommand::FailWorkflowToolDelivery {
            invocation_id,
            error_ref,
        } => {
            // A finished invocation leaves state, and nothing waits on its delivery.
            let Some(invocation) = state.workflow_tools.bound_invocations.get(&invocation_id)
            else {
                return Ok(Vec::new());
            };
            match state.workflow_tools.delivery_failures.get(&invocation_id) {
                // First terminal failure won; retried admission is a no-op.
                Some(existing) if existing == &error_ref => return Ok(Vec::new()),
                Some(_) => {
                    return reject(
                        CommandRejectionKind::Conflict,
                        format!(
                            "workflow tool invocation {invocation_id} already has a different delivery failure"
                        ),
                    );
                }
                None => {}
            }
            let mut proposals = vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::WorkflowTool(crate::WorkflowToolEvent::DeliveryFailed {
                    invocation_id: invocation_id.clone(),
                    error_ref: error_ref.clone(),
                }),
            )];
            // A dead receiver must never leave an unresolvable pending
            // promise: fail every still-pending keyed completion promise of
            // this invocation in the same append.
            fail_pending_completion_promises(
                state,
                invocation.completion_promises.as_ref(),
                &error_ref,
                &mut proposals,
            )?;
            Ok(proposals)
        }
        CoreAgentCommand::FailWorkflowToolStart {
            invocation_id,
            error_ref,
        } => {
            // A finished invocation leaves state, and nothing waits on its start.
            let Some(invocation) = state.workflow_tools.start_requests.get(&invocation_id) else {
                return Ok(Vec::new());
            };
            match state.workflow_tools.start_failures.get(&invocation_id) {
                // First terminal failure won; retried admission is a no-op.
                Some(existing) if existing == &error_ref => return Ok(Vec::new()),
                Some(_) => {
                    return reject(
                        CommandRejectionKind::Conflict,
                        format!(
                            "workflow tool start intent {invocation_id} already has a different terminal failure"
                        ),
                    );
                }
                None => {}
            }
            let mut proposals = vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::WorkflowTool(crate::WorkflowToolEvent::StartFailed {
                    invocation_id: invocation_id.clone(),
                    error_ref: error_ref.clone(),
                }),
            )];
            // An unstartable execution must never leave an unresolvable
            // pending promise.
            fail_pending_completion_promises(
                state,
                invocation.completion_promises.as_ref(),
                &error_ref,
                &mut proposals,
            )?;
            Ok(proposals)
        }
        CoreAgentCommand::ForceCancelRun { run_id } => {
            require_open(state)?;
            let Some(active_run) = state.runs.active.as_ref() else {
                // The run already reached a terminal state (or never
                // existed); the watchdog retry is an idempotent no-op.
                return Ok(Vec::new());
            };
            if active_run.run_id != run_id {
                return Ok(Vec::new());
            }
            let mut proposals = Vec::new();
            let closing = open_tool_group_closing_entries(state, active_run)?;
            if !closing.is_empty() {
                proposals.push(entries_applied_proposal(state, run_id, closing));
            }
            proposals.push(CoreAgentEventProposal::new(
                CoreAgentJoins {
                    run_id: Some(run_id),
                    ..CoreAgentJoins::default()
                },
                CoreAgentEvent::Run(RunEvent::ForceCancelled { run_id }),
            ));
            Ok(proposals)
        }
        CoreAgentCommand::FailRun {
            run_id,
            message_ref,
        } => {
            require_open(state)?;
            let Some(active_run) = state
                .runs
                .active
                .as_ref()
                .filter(|run| run.run_id == run_id)
            else {
                return Ok(Vec::new());
            };
            fail_run_proposals(state, active_run, message_ref).map_err(CommandError::Domain)
        }
        CoreAgentCommand::UnparkToolBatch(command) => {
            require_open(state)?;
            if let Some(message) =
                crate::core::drive::overtaken_unpark_claim(state, &command, observed_at_ms)
            {
                return reject(CommandRejectionKind::Conflict, message);
            }
            crate::core::drive::unpark_tool_batch_proposals(state, command)
                .map_err(CommandError::Domain)
        }
        CoreAgentCommand::ReplaceTools {
            expected_revision,
            tools,
        } => {
            require_open(state)?;
            require_tools_not_frozen(state)?;
            validate_expected_tool_revision(state, expected_revision)?;
            validate_tool_map(&tools).map_err(command_rejection_from_domain)?;

            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::ToolConfig(ToolConfigEvent::ToolsReplaced {
                    base_revision: state.tooling.revision,
                    tools,
                }),
            )])
        }
        CoreAgentCommand::PatchTools {
            expected_revision,
            patch,
        } => {
            require_open(state)?;
            require_tools_not_frozen(state)?;
            validate_expected_tool_revision(state, expected_revision)?;
            if patch.is_empty() {
                return Ok(Vec::new());
            }
            patch
                .apply_to(&state.tooling.tools)
                .map_err(command_rejection_from_domain)?;

            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::ToolConfig(ToolConfigEvent::ToolsPatched {
                    base_revision: state.tooling.revision,
                    patch,
                }),
            )])
        }
        CoreAgentCommand::SetActiveEnvironment { environment_id } => {
            require_open(state)?;
            let Some(environments) = state
                .lifecycle
                .config
                .as_ref()
                .and_then(|config| config.features.environments.as_ref())
            else {
                return reject(
                    CommandRejectionKind::Invalid,
                    "active environment requires the environments feature",
                );
            };
            if !environments.is_attached(environment_id.as_str()) {
                return reject(
                    CommandRejectionKind::Invalid,
                    format!("environment {environment_id} is not attached to this session"),
                );
            }
            if state.environment.active_environment_id.as_ref() == Some(&environment_id) {
                return Ok(Vec::new());
            }

            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Environment(crate::EnvironmentEvent::ActiveEnvironmentSet {
                    environment_id,
                }),
            )])
        }
        CoreAgentCommand::ClearActiveEnvironment => {
            require_open(state)?;
            if state.environment.active_environment_id.is_none() {
                return Ok(Vec::new());
            }

            Ok(vec![CoreAgentEventProposal::new(
                CoreAgentJoins::default(),
                CoreAgentEvent::Environment(crate::EnvironmentEvent::ActiveEnvironmentCleared),
            )])
        }
    }
}

/// One append that leaves nothing of the run for a later request to trip on: open
/// calls answered, approvals ended, accepted steering written down, then the failure.
/// A cancelling run's steering stays dropped, as it would have been.
fn fail_run_proposals(
    state: &CoreAgentState,
    active_run: &crate::ActiveRun,
    message_ref: crate::BlobRef,
) -> Result<Vec<CoreAgentEventProposal>, DomainError> {
    let run_id = active_run.run_id;
    let joins = CoreAgentJoins {
        run_id: Some(run_id),
        ..CoreAgentJoins::default()
    };
    let mut proposals = Vec::new();
    let mut base_revision = state.context.revision;
    let mut last_entry_id = state.id_cursors.last_context_entry_id;
    let closing = open_tool_group_closing_entries(state, active_run)?;
    if let Some(last) = closing.last() {
        last_entry_id = last.entry_id.as_u64();
        proposals.push(entries_applied_proposal(state, run_id, closing));
        base_revision += 1;
    }
    proposals.extend(open_interaction_expirations(active_run));
    if active_run.status != RunStatus::Cancelling {
        let steering = missing_steering_entries_after(state, last_entry_id)?;
        if !steering.is_empty() {
            proposals.push(CoreAgentEventProposal::new(
                joins.clone(),
                CoreAgentEvent::Context(ContextEvent::entries_applied(base_revision, steering)),
            ));
        }
    }
    proposals.push(CoreAgentEventProposal::new(
        joins,
        CoreAgentEvent::Run(RunEvent::Failed {
            run_id,
            failure: crate::RunFailure {
                kind: crate::RunFailureKind::Internal,
                message_ref: Some(message_ref),
                entry_ids: Vec::new(),
            },
        }),
    ));
    Ok(proposals)
}

fn validate_run_input(
    state: &CoreAgentState,
    config: &crate::RunConfig,
    facts: &crate::RunModelFacts,
    input: &[crate::ContextEntryInput],
) -> Result<(), CommandError> {
    validate_run_config_for_state(state, config).map_err(command_rejection_from_domain)?;
    let model = run_model(state, config)?;
    crate::core::components::model_facts::validate_run_model_facts(facts, &model).map_err(
        |error| {
            CommandError::Rejected(CommandRejection::new(
                CommandRejectionKind::Invalid,
                error.message(),
            ))
        },
    )?;
    if input.is_empty() {
        return reject(
            CommandRejectionKind::Invalid,
            "run input must contain at least one entry",
        );
    }
    crate::core::components::context::validate_run_input_entries(input)
        .map_err(command_rejection_from_domain)?;
    refuse_unreadable_input(facts, &model.model, input)
}

fn next_run_id(last: u64) -> Result<crate::RunId, DomainError> {
    last.checked_add(1)
        .map(crate::RunId::new)
        .ok_or_else(|| DomainError::InvariantViolation("run id cursor exhausted".to_owned()))
}

/// Settlement and acceptance share one append. Replay only applies the
/// recorded events, so an older settlement never creates a new run.
fn push_settlement(
    state: &CoreAgentState,
    promise: &crate::Promise,
    event: PromiseEvent,
    proposals: &mut Vec<CoreAgentEventProposal>,
) -> Result<(), CommandError> {
    let source = promise.detached_run_source(state, &event);
    proposals.push(CoreAgentEventProposal::new(
        CoreAgentJoins::default(),
        CoreAgentEvent::Promise(event),
    ));
    let Some(source) = source else {
        return Ok(());
    };
    // A failed invocation can settle several keyed completions at once.
    let last = proposals
        .iter()
        .rev()
        .find_map(|p| match &p.event {
            CoreAgentEvent::Run(RunEvent::Accepted(run)) => Some(run.run_id.as_u64()),
            _ => None,
        })
        .unwrap_or(state.id_cursors.last_run_id);
    let run_id = next_run_id(last)?;
    let submission_id = Some(promise.promise_id.followup_submission_id());
    proposals.push(CoreAgentEventProposal::new(
        CoreAgentJoins {
            run_id: Some(run_id),
            submission_id: submission_id.clone(),
            ..Default::default()
        },
        CoreAgentEvent::Run(RunEvent::Accepted(crate::AcceptedRunEvent {
            run_id,
            submission_id,
            source,
            run_config: Default::default(),
            model_facts: Default::default(),
            config_revision: state.lifecycle.config_revision,
            notify_on_terminal: Vec::new(),
            requested_by: None,
        })),
    ));
    Ok(())
}

fn fail_pending_completion_promises(
    state: &CoreAgentState,
    completion_promises: Option<&std::collections::BTreeMap<String, crate::PromiseId>>,
    error_ref: &crate::BlobRef,
    proposals: &mut Vec<CoreAgentEventProposal>,
) -> Result<(), CommandError> {
    if let Some(promises) = completion_promises {
        for promise_id in promises.values() {
            let Some(promise) = state.promises.promises.get(promise_id) else {
                continue;
            };
            if promise.status.is_terminal() {
                continue;
            }
            push_settlement(
                state,
                promise,
                PromiseEvent::Failed {
                    promise_id: promise_id.clone(),
                    error_ref: Some(error_ref.clone()),
                },
                proposals,
            )?;
        }
    }
    Ok(())
}

fn require_no_active_or_queued_work(
    state: &CoreAgentState,
    message: &'static str,
) -> Result<(), CommandError> {
    if state.runs.active.is_some()
        || !state.runs.queued.is_empty()
        || state.context.compaction.is_pending()
    {
        reject(CommandRejectionKind::ActiveWork, message)
    } else {
        Ok(())
    }
}

fn require_tools_not_frozen(state: &CoreAgentState) -> Result<(), CommandError> {
    if crate::tools_frozen(state) {
        reject(
            CommandRejectionKind::ActiveWork,
            "tools cannot change between a turn's start and the end of its tool batch",
        )
    } else {
        Ok(())
    }
}

fn validate_expected_tool_revision(
    state: &CoreAgentState,
    expected_revision: Option<u64>,
) -> Result<(), CommandError> {
    if let Some(expected_revision) = expected_revision {
        let actual_revision = state.tooling.revision;
        if expected_revision != actual_revision {
            return reject(
                CommandRejectionKind::RevisionConflict,
                format!(
                    "expected tool revision {}, got {}",
                    expected_revision, actual_revision
                ),
            );
        }
    }
    Ok(())
}

fn validate_expected_context_revision(
    state: &CoreAgentState,
    expected_revision: Option<u64>,
) -> Result<(), CommandError> {
    if let Some(expected) = expected_revision {
        let actual = state.context.revision;
        if expected != actual {
            return Err(CommandError::Rejected(
                CommandRejection::context_revision_conflict(expected, actual),
            ));
        }
    }
    Ok(())
}

fn require_no_pending_compaction(
    state: &CoreAgentState,
    message: &'static str,
) -> Result<(), CommandError> {
    if state.context.compaction.is_pending() {
        reject(CommandRejectionKind::ActiveWork, message)
    } else {
        Ok(())
    }
}

fn require_open(state: &CoreAgentState) -> Result<(), CommandError> {
    if state.lifecycle.status == CoreAgentStatus::Open {
        Ok(())
    } else {
        reject(
            CommandRejectionKind::SessionLifecycle,
            "session must be open",
        )
    }
}

fn validate_caller_submission(id: &crate::SubmissionId) -> Result<(), CommandError> {
    if id
        .as_str()
        .starts_with(crate::QUEUED_STEERING_SUBMISSION_PREFIX)
    {
        return reject(
            CommandRejectionKind::Invalid,
            "reserved queued steering submission id",
        );
    }
    Ok(())
}

fn queued_cancellation(
    run_id: crate::RunId,
    requested_by: Option<crate::Attribution>,
) -> CoreAgentEventProposal {
    CoreAgentEventProposal::new(
        CoreAgentJoins {
            run_id: Some(run_id),
            ..CoreAgentJoins::default()
        },
        CoreAgentEvent::Run(RunEvent::QueuedCancelled {
            run_id,
            requested_by,
        }),
    )
}

fn steering_proposal(
    state: &CoreAgentState,
    active_run: &crate::ActiveRun,
    submission_id: crate::SubmissionId,
    input: Vec<crate::ContextEntryInput>,
    requested_by: Option<crate::Attribution>,
) -> Result<CoreAgentEventProposal, CommandError> {
    crate::core::components::context::validate_steering_input_entries(&input)
        .map_err(command_rejection_from_domain)?;
    let steered_model = run_model(state, &active_run.run_config)?;
    refuse_unreadable_input(&active_run.model_facts, &steered_model.model, &input)?;
    let next_steering_id = state
        .id_cursors
        .last_steering_id
        .checked_add(1)
        .ok_or_else(|| {
            CommandError::Domain(DomainError::InvariantViolation(
                "steering id cursor exhausted".to_owned(),
            ))
        })?;
    let joins = CoreAgentJoins {
        run_id: Some(active_run.run_id),
        submission_id: Some(submission_id.clone()),
        ..CoreAgentJoins::default()
    };
    Ok(CoreAgentEventProposal::new(
        joins,
        CoreAgentEvent::Run(RunEvent::SteeringAccepted {
            run_id: active_run.run_id,
            steering_id: crate::SteeringId::new(next_steering_id),
            submission_id,
            input,
            requested_by,
        }),
    ))
}

/// The run a steering command targets: the active run while it is `Running`
/// or `Parked`. Steering can interrupt an explicit await. Joined calls and
/// blocking interactions still have to finish before the next model step.
fn steering_target(
    state: &CoreAgentState,
    run_id: crate::RunId,
) -> Result<&crate::ActiveRun, CommandError> {
    let Some(active_run) = state.runs.active.as_ref() else {
        return reject(
            CommandRejectionKind::MissingActiveRun,
            "command requires an active run",
        );
    };
    if !matches!(active_run.status, RunStatus::Running | RunStatus::Parked) {
        return reject(
            CommandRejectionKind::ActiveWork,
            "the run is cancelling and accepts no further commands",
        );
    }
    if active_run.run_id != run_id {
        return reject(
            CommandRejectionKind::UnknownReference,
            format!("steering target run {run_id} is no longer active"),
        );
    }
    Ok(active_run)
}

fn reject<T>(kind: CommandRejectionKind, message: impl Into<String>) -> Result<T, CommandError> {
    Err(CommandError::Rejected(CommandRejection::new(kind, message)))
}

fn command_rejection_from_domain(error: DomainError) -> CommandError {
    let kind = match error {
        DomainError::ProviderCompatibility(_) => CommandRejectionKind::ProviderCompatibility,
        DomainError::InvariantViolation(_) | DomainError::EventOrdering(_) => {
            CommandRejectionKind::Invalid
        }
    };
    CommandError::Rejected(CommandRejection::new(kind, error.message()))
}

fn unknown_reference_rejection_from_domain(error: DomainError) -> CommandError {
    CommandError::Rejected(CommandRejection::new(
        CommandRejectionKind::UnknownReference,
        error.message(),
    ))
}

/// Sessions opened before an unset compaction policy stayed unset had standalone
/// compaction with no thresholds written into their settings. A document that leaves
/// compaction unset meant exactly that policy then, so it keeps what is written:
/// replaying an old no-op replacement stays a no-op, and the session keeps the policy
/// its history ran with.
fn keep_written_standalone_compaction(
    config: &mut crate::SessionConfig,
    current: &crate::SessionConfig,
) {
    let written = crate::CompactionPolicy::ProviderStandalone {
        compact_threshold_tokens: None,
        target_tokens: None,
    };
    if config.context.compaction.is_none() && current.context.compaction.as_ref() == Some(&written)
    {
        config.context.compaction = Some(written);
    }
}

/// The model a run with this configuration generates with.
fn run_model(
    state: &CoreAgentState,
    run_config: &crate::RunConfig,
) -> Result<crate::ModelSelection, CommandError> {
    let config = state.lifecycle.config.as_ref().ok_or_else(|| {
        CommandError::Domain(DomainError::InvariantViolation(
            "open session is missing config".to_owned(),
        ))
    })?;
    Ok(run_config
        .model_override
        .clone()
        .unwrap_or_else(|| config.model.clone()))
}

/// Refuses input the run's model is known not to read, so whoever sent it hears so
/// now rather than from a failed run. What a model reads is known only from the
/// facts its run recorded; with none, the adapter judges at request time.
fn refuse_unreadable_input(
    facts: &crate::RunModelFacts,
    model: &str,
    input: &[crate::ContextEntryInput],
) -> Result<(), CommandError> {
    match crate::core::components::model_facts::unreadable_input_message(facts, model, input) {
        Some(message) => reject(CommandRejectionKind::InputTypeUnsupported, message),
        None => Ok(()),
    }
}

/// Facts for a run an interaction response starts. That run is admitted here, not
/// through run preparation, and the harness asks nobody about models. The last
/// generation recorded what its run's model was resolved to, so a run on the same
/// model takes those facts. Its limit is taken only when the session declares none
/// for the model, as preparation would have resolved it.
fn interaction_run_model_facts(
    state: &CoreAgentState,
    run_config: &crate::RunConfig,
) -> crate::RunModelFacts {
    let (Some(config), Some(generation)) = (
        state.lifecycle.config.as_ref(),
        state.context.last_generation.as_ref(),
    ) else {
        return crate::RunModelFacts::default();
    };
    let model = run_config.model_override.as_ref().unwrap_or(&config.model);
    if generation.model != *model {
        return crate::RunModelFacts::default();
    }
    let declared = model == &config.model && config.context.input_limit_tokens.is_some();
    crate::RunModelFacts {
        input_limit_tokens: generation.input_limit_tokens.filter(|_| !declared),
        input_types: generation.input_types.clone(),
        model_defaults: generation.model_defaults.clone(),
    }
}

/// A response settles one open interaction. A blocking one resumes the call it
/// holds. A non-blocking one hands its delivery input to the session: it steers
/// the active run, or starts a run when none accepts steering. A decline reaches
/// only the run that raised the interaction, while that run is active.
fn admit_interaction_response(
    state: &CoreAgentState,
    command: crate::InteractionResponseCommand,
    observed_at_ms: u64,
) -> Result<Vec<CoreAgentEventProposal>, CommandError> {
    use crate::{InteractionAction, InteractionResponseCommand};
    require_open(state)?;
    crate::core::components::interaction::validate_note(command.note.as_deref())
        .map_err(command_rejection_from_domain)?;
    let Some(record) = crate::open_interaction(state, &command.interaction_id) else {
        if command
            .delivery
            .as_ref()
            .is_some_and(|delivery| interaction_delivery_landed(state, delivery))
        {
            // A retried response whose input already reached the session.
            return Ok(Vec::new());
        }
        return if interaction_was_raised(state, &command.interaction_id) {
            reject(
                CommandRejectionKind::InteractionAlreadySettled,
                format!("interaction {} is already settled", command.interaction_id),
            )
        } else {
            reject(
                CommandRejectionKind::UnknownReference,
                format!("unknown interaction {}", command.interaction_id),
            )
        };
    };
    crate::validate_interaction_values(&record.request.fields, command.action, &command.values)
        .map_err(|message| {
            CommandError::Rejected(CommandRejection::new(
                CommandRejectionKind::Invalid,
                message,
            ))
        })?;
    let origin_run = record.request.run_id;
    let InteractionResponseCommand {
        interaction_id,
        action,
        values,
        note,
        responded_by,
        response,
        delivery,
    } = command;
    let responded = CoreAgentEvent::Interaction(InteractionEvent::Responded {
        interaction_id: interaction_id.clone(),
        run_id: origin_run,
        action,
        values,
        note,
        responded_by: responded_by.clone(),
    });

    if !record.request.is_blocking() {
        if response.is_some() {
            return reject(
                CommandRejectionKind::Invalid,
                "a non-blocking interaction takes no provider response context",
            );
        }
        let steerable = state
            .runs
            .active
            .as_ref()
            .filter(|run| matches!(run.status, RunStatus::Running | RunStatus::Parked));
        // Joined to the run that raised it, so that run's events show it settled.
        let mut proposals = vec![CoreAgentEventProposal::new(
            CoreAgentJoins {
                run_id: Some(origin_run),
                ..CoreAgentJoins::default()
            },
            responded,
        )];
        let Some(delivery) = delivery else {
            if action == InteractionAction::Accept {
                return reject(
                    CommandRejectionKind::Invalid,
                    "an accepted non-blocking response needs its delivery input",
                );
            }
            return Ok(proposals);
        };
        let follow_up = match (action, steerable) {
            (_, Some(run)) if action == InteractionAction::Accept || run.run_id == origin_run => {
                Some(CoreAgentCommand::RequestRunSteering {
                    run_id: run.run_id,
                    submission_id: delivery.submission_id,
                    input: delivery.input,
                    requested_by: responded_by,
                })
            }
            (InteractionAction::Accept, _) => {
                let model_facts = interaction_run_model_facts(state, &delivery.run_config);
                Some(CoreAgentCommand::RequestRun(crate::RunRequestCommand {
                    submission_id: Some(delivery.submission_id),
                    source: RunRequestSource::Input {
                        input: delivery.input,
                    },
                    run_config: delivery.run_config,
                    model_facts,
                    notify_on_terminal: Vec::new(),
                    requested_by: responded_by,
                }))
            }
            (InteractionAction::Decline, _) => None,
        };
        if let Some(follow_up) = follow_up {
            proposals.extend(admit_command(state, follow_up, observed_at_ms)?);
        }
        return Ok(proposals);
    }

    if delivery.is_some() {
        return reject(
            CommandRejectionKind::Invalid,
            "a blocking interaction takes no delivery input",
        );
    }
    let active_run = state
        .runs
        .active
        .as_ref()
        .filter(|run| run.run_id == origin_run)
        .ok_or_else(|| {
            CommandError::Rejected(CommandRejection::new(
                CommandRejectionKind::UnknownReference,
                format!("run {origin_run} is not active"),
            ))
        })?;
    if !matches!(active_run.status, RunStatus::Running | RunStatus::Parked) {
        return reject(
            CommandRejectionKind::ActiveWork,
            "the run that raised this interaction no longer accepts responses",
        );
    }
    let provider_expectation = match &record.request.continuation {
        InteractionContinuation::ProviderMcp {
            provider_request_id,
        } => Some((
            provider_request_id.as_str(),
            action == InteractionAction::Accept,
        )),
        InteractionContinuation::RuntimeMcp { .. } | InteractionContinuation::Input => None,
    };
    if let Some((expected_provider_id, expected_approve)) = provider_expectation {
        match response.as_ref().map(|response| &response.kind) {
            Some(crate::ContextEntryKind::McpApprovalResponse {
                approval_request_id,
                approve,
            }) if approval_request_id == expected_provider_id && *approve == expected_approve => {}
            _ => {
                return reject(
                    CommandRejectionKind::Invalid,
                    "approval response context does not match the pending continuation",
                );
            }
        }
    } else if response.is_some() {
        return reject(
            CommandRejectionKind::Invalid,
            "runtime MCP approval responses must not add provider response context",
        );
    }
    let entries = if let Some(response) = response {
        crate::core::components::context::context_entries_from_inputs(
            state,
            vec![(
                None,
                ContextEntrySource::InteractionResponse {
                    run_id: origin_run,
                    interaction_id,
                },
                response,
            )],
        )?
    } else {
        Vec::new()
    };
    let joins = CoreAgentJoins {
        run_id: Some(origin_run),
        ..CoreAgentJoins::default()
    };
    // The response being admitted is the last one the run waits on.
    let unparks = active_run.status == RunStatus::Parked
        && active_run.parked_tool_batch.is_none()
        && active_run.open_interactions().count() == 1;
    let mut proposals = vec![CoreAgentEventProposal::new(joins.clone(), responded)];
    if unparks {
        proposals.push(CoreAgentEventProposal::new(
            joins.clone(),
            CoreAgentEvent::Interaction(InteractionEvent::RunUnparked { run_id: origin_run }),
        ));
    }
    if !entries.is_empty() {
        proposals.push(CoreAgentEventProposal::new(
            joins,
            CoreAgentEvent::Context(ContextEvent::entries_applied(
                state.context.revision,
                entries,
            )),
        ));
    }
    Ok(proposals)
}

/// Whether this session raised the interaction, settled or not.
fn interaction_was_raised(state: &CoreAgentState, interaction_id: &crate::InteractionId) -> bool {
    interaction_id
        .as_str()
        .strip_prefix("interaction_")
        .and_then(|number| number.parse::<u64>().ok())
        .is_some_and(|number| number <= state.id_cursors.last_interaction_id)
}

/// Whether the input of a response already reached the session, as steering of
/// the active run or as a run.
fn interaction_delivery_landed(
    state: &CoreAgentState,
    delivery: &crate::InteractionDelivery,
) -> bool {
    if state.runs.active.as_ref().is_some_and(|run| {
        run.steering_for_submission(&delivery.submission_id)
            .is_some()
    }) {
        return true;
    }
    crate::core::components::run::match_existing_run_submission(
        state,
        &delivery.submission_id,
        &RunRequestSource::Input {
            input: delivery.input.clone(),
        },
        &delivery.run_config,
        &[],
    )
    .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BlobRef, Promise, PromiseId, PromiseOwnership, PromiseScope, PromiseSource, PromiseStatus,
    };
    use std::collections::BTreeMap;

    #[test]
    fn completion_failure_preserves_key_order_and_skips_missing_or_terminal_promises() {
        let mut state = CoreAgentState::new();
        for (number, status) in [
            (1, PromiseStatus::Pending),
            (2, PromiseStatus::Resolved),
            (3, PromiseStatus::Failed),
            (4, PromiseStatus::Cancelled),
            (5, PromiseStatus::Pending),
        ] {
            let promise_id = PromiseId::from_number(number);
            state.promises.promises.insert(
                promise_id.clone(),
                Promise {
                    promise_id,
                    source: PromiseSource::Workflow {
                        producer_workflow_id: "producer".into(),
                        producer_workflow_kind: "test".into(),
                        invocation_id: "invocation".into(),
                        completion_key: format!("key-{number}"),
                    },
                    scope: PromiseScope::Session,
                    ownership: PromiseOwnership::Runtime,
                    status,
                    payload_ref: None,
                    error_ref: None,
                    deadline_at_ms: None,
                },
            );
        }
        // Completion-key order deliberately differs from promise-ID order.
        let completions = BTreeMap::from([
            ("a".into(), PromiseId::from_number(5)),
            ("b".into(), PromiseId::from_number(2)),
            ("c".into(), PromiseId::from_number(3)),
            ("d".into(), PromiseId::from_number(4)),
            ("e".into(), PromiseId::from_number(6)),
            ("f".into(), PromiseId::from_number(1)),
        ]);
        let error_ref = BlobRef::from_bytes(b"workflow failed");
        let mut proposals = Vec::new();
        fail_pending_completion_promises(&state, None, &error_ref, &mut proposals).unwrap();
        assert!(proposals.is_empty());
        fail_pending_completion_promises(&state, Some(&completions), &error_ref, &mut proposals)
            .unwrap();
        let failed: Vec<_> = proposals
            .iter()
            .map(|proposal| {
                let CoreAgentEvent::Promise(PromiseEvent::Failed {
                    promise_id,
                    error_ref: actual_error,
                }) = &proposal.event
                else {
                    panic!("expected promise failure");
                };
                assert_eq!(actual_error.as_ref(), Some(&error_ref));
                promise_id.number()
            })
            .collect();
        assert_eq!(failed, [5, 1]);

        // An open session also accepts each detached result, in completion
        // key order, without allocating the same run twice.
        state.lifecycle.status = CoreAgentStatus::Open;
        state.id_cursors.last_run_id = 17;
        proposals.clear();
        fail_pending_completion_promises(&state, Some(&completions), &error_ref, &mut proposals)
            .unwrap();
        assert_eq!(proposals.len(), 4);
        for (pair, (number, run_id)) in proposals.as_chunks::<2>().0.iter().zip([(5, 18), (1, 19)])
        {
            assert!(
                matches!(&pair[0].event, CoreAgentEvent::Promise(PromiseEvent::Failed { promise_id, .. }) if promise_id.number() == number)
            );
            let CoreAgentEvent::Run(RunEvent::Accepted(accepted)) = &pair[1].event else {
                panic!("missing follow-up")
            };
            assert_eq!(accepted.run_id, crate::RunId::new(run_id));
            assert_eq!(
                accepted.source,
                RunSource::DetachedPromise {
                    promise_id: PromiseId::from_number(number),
                    status: PromiseStatus::Failed,
                    payload_ref: None,
                    error_ref: Some(error_ref.clone()),
                }
            );
        }
    }
}
