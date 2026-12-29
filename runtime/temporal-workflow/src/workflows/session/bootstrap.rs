use super::*;

pub(super) async fn initialize(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    args: AgentSessionArgs,
) -> anyhow::Result<()> {
    if let Some(continuation) = args.continuation_state.as_ref()
        && continuation.version != AgentSessionContinuationState::VERSION
    {
        anyhow::bail!(
            "unsupported agent session continuation state version: {}",
            continuation.version
        );
    }
    let expected_workflow_id = compose_workflow_id(args.universe_id, &args.session_id);
    if ctx.workflow_id() != expected_workflow_id {
        anyhow::bail!(
            "agent workflow id must equal {{universe_id}}/{{session_id}}: workflow_id={} expected={}",
            ctx.workflow_id(),
            expected_workflow_id
        );
    }
    let observed_at_ms = workflow_time_ms(ctx);
    // the activity reduces the durable log internally and returns compact
    // state. The full event log no longer crosses the activity boundary, so this
    // bootstrap path carries active context plus retained run metadata rather than
    // transcript-sized event history.
    let loaded = crate::workflows::fail_task_if_undecodable(
        ctx.execute_activity(
            WorkflowActivities::create_or_load_session,
            CreateOrLoadSessionRequest {
                session_id: args.session_id.clone(),
                display_name_source: args.display_name_source,
                display_name: args.display_name.clone(),
                metadata: args.metadata.clone(),
                delete_after_close_ms: args.delete_after_close_ms,
                chosen_config: args.chosen_config.clone(),
                observed_at_ms,
            },
            activity_options(),
        )
        .await,
    )
    .map_err(|error| anyhow::anyhow!(errors::activity_failure_message(&error)))?;

    let is_fresh_session = loaded.fresh_session;
    let core_state = loaded.core_state.unwrap_or_else(CoreAgentState::new);
    if !args.restart {
        validate_session_creation_identity(
            args.universe_id,
            &core_state,
            is_fresh_session,
            args.workflow_tools.as_ref(),
        )?;
    } else if is_fresh_session {
        anyhow::bail!("session {} has no log to restart from", args.session_id);
    }
    ctx.state_mut(|state| {
        state.universe_id = Some(args.universe_id);
        state.session_id = Some(args.session_id.clone());
        state.core_state = core_state;
        if let Some(continuation) = args.continuation_state.as_ref() {
            state.admission_failures = continuation.admission_failures.clone();
            state.ready = continuation.ready;
            state.operation_outcomes = continuation.operation_outcomes.clone();
            state.pending_execution_cancels = continuation.pending_execution_cancels.clone();
            state.pending_command_stops = continuation.pending_command_stops.clone();
        }
        state.initialized = true;
    });

    if is_fresh_session {
        open_new_session(ctx, args).await?;
    }
    Ok(())
}

async fn open_new_session(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    args: AgentSessionArgs,
) -> anyhow::Result<()> {
    let (key, text) = match args.instructions {
        Some(text) => (crate::CONFIG_INSTRUCTIONS_CONTEXT_KEY, text),
        None => (
            "instructions.000.default",
            default_instructions().to_owned(),
        ),
    };
    let instructions_ref = ctx
        .execute_activity(
            WorkflowActivities::put_blob,
            PutBlobRequest {
                bytes: text.into_bytes(),
            },
            activity_options(),
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut drive = drive_from_state(ctx)?;
    let mut opening = preparation_candidate::PreparationCandidate::new(&drive);
    let now = workflow_time_ms(ctx);
    let open = match args.workflow_tools {
        Some(workflow_tools) => CoreAgentCommand::OpenDeclaredSession {
            config: args.session_config,
            origin: args.config_origin,
            session_universe_id: args.universe_id,
            workflow_tools,
        },
        None => CoreAgentCommand::OpenSession {
            config: args.session_config,
            origin: args.config_origin,
        },
    };
    opening.push(open, now)?;
    opening.push(
        CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key: ContextEntryKey::new(key),
            entry: crate::config_instructions_input(instructions_ref),
        },
        now,
    )?;
    let batch = opening.finish(&drive)?;
    drive::append_events(ctx, &mut drive, batch.expected_head, batch.events).await?;
    Ok(())
}

pub(super) fn validate_session_creation_identity(
    universe_id: uuid::Uuid,
    state: &CoreAgentState,
    is_fresh_session: bool,
    workflow_tools: Option<&harness::DeclaredSessionWorkflowTools>,
) -> anyhow::Result<()> {
    let admitted = workflow_tools
        .map(|tools| tools.admit(universe_id))
        .transpose()?;
    if is_fresh_session {
        return Ok(());
    }

    match (
        state
            .workflow_tools
            .declared_creation_fingerprint
            .as_deref(),
        admitted.as_ref(),
    ) {
        (None, None) => Ok(()),
        (Some(actual), Some(expected))
            if state.workflow_tools.session_universe_id == Some(universe_id)
                && actual == expected.creation_fingerprint =>
        {
            Ok(())
        }
        (Some(_), None) => {
            anyhow::bail!("declared session restart is missing its workflow-tool declaration")
        }
        (None, Some(_)) => {
            anyhow::bail!("existing undeclared session cannot be reopened as a declared session")
        }
        (Some(_), Some(_)) => {
            anyhow::bail!("declared session creation fingerprint conflicts with durable state")
        }
    }
}
