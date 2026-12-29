//! The environment connection and all native frame bytes stay in the activity.
pub(super) mod import;

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use super::{
    common::{activity_error, non_retryable_activity_error as invalid, session_store_failure},
    environment_access::{client_activity_error, client_activity_error_with, usable_instance},
    state::ActivityState,
};
use acp::{NoteFit, PromptBudget, input_block_bytes};
use environment_client::DataClient;
use environment_protocol::{
    bytes::ByteChunk,
    data::server::{
        SendServerParams, ServerInstanceState, ServerMessage, ServerSendOutcome, StartServerParams,
        StopServerParams,
    },
    error::ProtocolErrorKind,
    ids::{ServerDriverId, ServerInstanceId, ServerName, ServerOperationId},
    paths::EnvironmentPath,
};
use harness::{
    EnvironmentId,
    external::{ExternalCodec, ExternalEvent, ExternalSessionState},
    storage::{CreateSession, SessionEngine, SessionStoreError},
};
use temporal_workflow::{
    AppendEventsRequest, ExternalOpenRequest, ExternalOpenResult, ExternalStartReport,
    ExternalTransportOperation, ExternalTransportRequest,
};
use temporalio_sdk::activities::ActivityError;

use crate::{
    environment_variables::{VariableTarget, missing_suffix},
    environments::workspaces::gate::{FolderGate, FolderReadiness},
    external_log::{ExternalLogError, fold},
};

fn log_failure(error: ExternalLogError) -> ActivityError {
    match error {
        ExternalLogError::Store(error) => session_store_failure(error),
        error @ ExternalLogError::Codec(_) => invalid(error),
    }
}

/// A stored log continues only under the binding that opened it.
fn same_binding(
    state: &ExternalSessionState,
    args: &temporal_workflow::ExternalSessionArgs,
) -> bool {
    state.binding.as_ref().is_some_and(|binding| {
        binding.environment_id == args.environment_id.as_str()
            && binding.agent_id == args.agent_id
            && binding.driver == crate::environments::ACP_DRIVER
            && binding.cwd.is_some()
            && crate::environments::may_be_directory(
                args.working_directory.as_deref(),
                binding.cwd.as_deref(),
            )
    })
}

async fn client(state: &ActivityState, id: &EnvironmentId) -> Result<DataClient, ActivityError> {
    let deps = state
        .environments()
        .ok_or_else(|| invalid(anyhow::anyhow!("environment activities are unavailable")))?;
    let id = environments::EnvironmentId::try_new(id.as_str()).map_err(invalid)?;
    let record = usable_instance(deps, &id).await?;
    let gateway = deps
        .gateway
        .as_ref()
        .ok_or_else(|| invalid(anyhow::anyhow!("environment gateway is unavailable")))?;
    let (client, _) = DataClient::connect_initialized(
        &gateway.endpoint_for(deps.universe_id, &record),
        gateway
            .connect_options("lightspeed-external-session")
            .with_request_timeout(Duration::from_secs(30)),
    )
    .await
    .map_err(client_activity_error)?;
    Ok(client)
}

fn require_agent(client: &DataClient, agent_id: &str) -> Result<(), ActivityError> {
    // An agent is an `acp` server. A server of another driver that shares
    // the name is not an agent.
    client
        .initialize_response()
        .capabilities
        .server
        .as_ref()
        .and_then(|capability| {
            capability.servers.iter().find(|server| {
                server.driver.as_str() == crate::environments::ACP_DRIVER
                    && server.name.as_str() == agent_id
            })
        })
        .ok_or_else(|| {
            invalid(anyhow::anyhow!(
                "environment does not advertise agent {agent_id}"
            ))
        })?;
    Ok(())
}

pub(super) async fn open(
    state: &ActivityState,
    request: ExternalOpenRequest,
) -> Result<ExternalOpenResult, ActivityError> {
    let args = request.args;
    let store = &state.storage().sessions;
    let initial_config = (!args.options.is_empty()).then(|| ExternalEvent::ConfigChanged {
        revision: 1,
        options: args.options.clone(),
    });
    let record = store
        .load_session(&args.session_id)
        .await
        .map_err(session_store_failure)?;
    if let Some(parent) = &args.parent_session_id
        && !record.as_ref().and_then(|row| row.origin.as_ref()).is_some_and(|origin| {
            origin.parent_session_id == *parent && matches!(&origin.agent,
                harness::storage::SubagentOriginAgent::External { external }
                    if external.environment_id == args.environment_id.as_str() && external.agent_id == args.agent_id)
        })
    {
        return Err(invalid(anyhow::anyhow!("external child reservation is missing or has a different binding")));
    }
    if let Some(record) = record {
        if record.engine != SessionEngine::External {
            return Err(invalid(anyhow::anyhow!(
                "session belongs to a different engine"
            )));
        }
        // A log that exists is continued, whatever the request's initial
        // settings: the log records the settings in effect.
        if record.head.is_some() {
            let state = fold(store.as_ref(), &args.session_id)
                .await
                .map_err(log_failure)?;
            if !same_binding(&state, &args) {
                return Err(invalid(anyhow::anyhow!(
                    "external session already has a different binding"
                )));
            }
            return Ok(ExternalOpenResult { state });
        }
    }
    let client = client(state, &args.environment_id).await?;
    require_agent(&client, &args.agent_id)?;
    let default = &client.initialize_response().default_cwd;
    let cwd = match &args.working_directory {
        Some(directory) => environment_client::paths::resolve(default, directory)
            .map_err(invalid)?
            .as_str()
            .to_owned(),
        None => default.as_str().to_owned(),
    };
    if args.parent_session_id.is_none() {
        match store
            .create_session_with_engine(
                CreateSession {
                    session_id: args.session_id.clone(),
                    display_name_source: args.display_name_source,
                    display_name: args.display_name,
                    metadata: args.metadata,
                    origin: None,
                    delete_after_close_ms: args.delete_after_close_ms,
                    created_at_ms: request.observed_at_ms,
                },
                SessionEngine::External,
            )
            .await
        {
            Ok(_) => {}
            Err(SessionStoreError::SessionAlreadyExists { .. }) => {
                if !store
                    .load_session(&args.session_id)
                    .await
                    .map_err(session_store_failure)?
                    .is_some_and(|r| r.engine == SessionEngine::External)
                {
                    return Err(invalid(anyhow::anyhow!("session engine conflict")));
                }
            }
            Err(error) => return Err(session_store_failure(error)),
        }
    }
    let events: Vec<_> = std::iter::once(ExternalEvent::Opened {
        environment_id: args.environment_id.to_string(),
        agent_id: args.agent_id,
        driver: crate::environments::ACP_DRIVER.into(),
        cwd: Some(cwd),
    })
    .chain(initial_config)
    .collect();
    let result = super::storage::append_events(
        state.storage(),
        AppendEventsRequest {
            session_id: args.session_id,
            expected_head: None,
            events: events
                .iter()
                .map(|event| event.uncommitted(request.observed_at_ms).map_err(invalid))
                .collect::<Result<_, _>>()?,
        },
    )
    .await?;
    if result.entries.len() != events.len() {
        return Err(invalid(anyhow::anyhow!("missing session open receipt")));
    }
    let mut state = ExternalSessionState::default();
    for (entry, event) in result.entries.iter().zip(&events) {
        state.apply(&entry.position, event);
    }
    Ok(ExternalOpenResult { state })
}

// ACP receives plain text blocks. Budget the same heading the transport
// adds to the stored catalog body, without changing its content address.
fn identity_block(body: &str) -> String {
    format!("Session identity:\n\n{body}")
}

async fn prompt_text(
    state: &ActivityState,
    entry: &harness::ContextEntryInput,
    remaining: u64,
) -> Result<Option<String>, ActivityError> {
    let blobs = &state.storage().blobs;
    let reference = &entry.content.content_ref;
    if blobs
        .stat_blob(reference)
        .await
        .map_err(activity_error)?
        .byte_len
        > remaining
    {
        return Ok(None);
    }
    let bytes = blobs.read_bytes(reference).await.map_err(activity_error)?;
    let text = String::from_utf8(bytes).map_err(invalid)?;
    if matches!(entry.kind, harness::ContextEntryKind::Catalog { .. }) {
        let block = identity_block(&text);
        return Ok((block.len() as u64 <= remaining).then_some(block));
    }
    Ok(Some(text))
}

async fn text_block_size(
    state: &ActivityState,
    entry: &harness::ContextEntryInput,
    max: u64,
) -> Result<Option<u64>, ActivityError> {
    let Some(text) = prompt_text(state, entry, max).await? else {
        return Ok(None);
    };
    Ok(Some(input_block_bytes(&text)))
}

pub(super) async fn prompt_notes(
    state: &ActivityState,
    request: temporal_workflow::ExternalPromptNotesRequest,
) -> Result<temporal_workflow::ExternalPromptNotes, ActivityError> {
    if let Some(deps) = state.environments() {
        let id = environments::EnvironmentId::try_new(request.environment_id.as_str())
            .map_err(invalid)?;
        if let Some(reason) = wait_before_turn(&deps.folders, &id).await? {
            return Ok(temporal_workflow::ExternalPromptNotes {
                dispatch: None,
                entries: Vec::new(),
                not_ready: Some(reason),
            });
        }
    }
    let identity = super::context_refresh::changed_identity(
        state,
        &request.session_id,
        request.previous_identity.as_ref(),
    )
    .await?;
    let has_notes = request.after < request.through;
    if identity.is_none() && !has_notes {
        return Ok(temporal_workflow::ExternalPromptNotes {
            dispatch: None,
            entries: Vec::new(),
            not_ready: None,
        });
    }
    let client = client(state, &request.environment_id).await?;
    let limit = client
        .initialize_response()
        .limits
        .server
        .as_ref()
        .ok_or_else(|| invalid(anyhow::anyhow!("agent capabilities unavailable")))?
        .max_message_bytes;
    let mut budget = PromptBudget::new(&request.command, limit);
    for entry in request.source.input() {
        let size = text_block_size(state, entry, budget.remaining())
            .await?
            .unwrap_or(budget.remaining());
        budget.reserve_input(size);
    }

    // Never truncate explicit input. Leave the old snapshot in place if
    // this frame is full, so a later prompt can carry the replacement.
    let identity = match identity {
        Some(text) if budget.try_reserve_input(input_block_bytes(&identity_block(&text))) => Some(
            state
                .storage()
                .blobs
                .put_bytes(text.into_bytes())
                .await
                .map_err(activity_error)?,
        ),
        _ => None,
    };
    // Return references only, bounding the Temporal activity result even for many tiny notes.
    let notes = if has_notes {
        state
            .storage()
            .sessions
            .read_external_agent_messages(harness::storage::ReadSessionEventRange {
                session_id: request.session_id,
                after: harness::EventSeq::new(request.after),
                through: harness::EventSeq::new(request.through),
                limit: 512,
            })
            .await
            .map_err(session_store_failure)?
    } else {
        Vec::new()
    };
    let mut dispatch = harness::external::ExternalAgentMessageDispatch {
        identity,
        through: request.after,
        deferred: false,
        undeliverable: Vec::new(),
        max_message_bytes: limit,
    };
    let mut entries = Vec::new();
    for item in notes {
        let ExternalEvent::AgentMessageAccepted { entry, .. } =
            ExternalCodec.decode_event(&item.event).map_err(invalid)?
        else {
            return Err(invalid(anyhow::anyhow!("unexpected external note event")));
        };
        let seq = item.position.seq.as_u64();
        match budget.fit_note(text_block_size(state, &entry, budget.max_note_bytes()).await?) {
            NoteFit::Included => entries.push(entry),
            NoteFit::Undeliverable => dispatch.undeliverable.push(seq),
            NoteFit::Deferred => break,
        }
        dispatch.through = seq;
    }
    dispatch.deferred = dispatch.through < request.through;
    Ok(temporal_workflow::ExternalPromptNotes {
        dispatch: Some(dispatch),
        entries,
        not_ready: None,
    })
}

pub(super) async fn transport(
    state: &ActivityState,
    request: ExternalTransportRequest,
) -> Result<Option<ExternalStartReport>, ActivityError> {
    let client = client(state, &request.environment_id).await?;
    let instance_id = ServerInstanceId::new(request.instance_id).map_err(invalid)?;
    match request.operation {
        ExternalTransportOperation::Start { agent_id, cwd } => {
            require_agent(&client, &agent_id)?;
            let mut params = StartServerParams::named(
                ServerDriverId::new(crate::environments::ACP_DRIVER).map_err(invalid)?,
                ServerName::new(agent_id).map_err(invalid)?,
                instance_id,
                Some(EnvironmentPath::new(cwd).map_err(invalid)?),
            );
            let deps = state.environments().ok_or_else(|| {
                invalid(anyhow::anyhow!("environment activities are unavailable"))
            })?;
            let id = environments::EnvironmentId::try_new(request.environment_id.as_str())
                .map_err(invalid)?;
            let own = BTreeMap::new();
            let (variables, folders) = tokio::join!(
                deps.variables.resolve(
                    &id,
                    VariableTarget::from(client.initialize_response()),
                    &own,
                ),
                wait_for_folders(&deps.folders, &id),
            );
            folders?;
            let missing = variables
                .map_err(activity_error)?
                .add_to_server(&mut params);
            let note = missing_suffix(&missing);
            if !missing.is_empty() {
                tracing::warn!(
                    environment_id = %id,
                    agent_id = %params.name,
                    "an installed agent starts without all variables{note}"
                );
            }
            let result = client
                .start_server(&params)
                .await
                .map_err(|error| client_activity_error_with(error, &note))?;
            match result.state {
                ServerInstanceState::Running {} => {
                    return Ok((!missing.is_empty()).then(|| {
                        ExternalStartReport::new(
                            missing
                                .iter()
                                .map(|variable| (variable.name.as_str(), variable.reason.as_str())),
                        )
                    }));
                }
                ServerInstanceState::Starting {} => {
                    return Err(activity_error(anyhow::anyhow!(
                        "external agent is starting"
                    )));
                }
                state => {
                    return Err(invalid(anyhow::anyhow!(
                        "external agent launch ended: {state:?}{note}"
                    )));
                }
            }
        }
        ExternalTransportOperation::Send { command, prompt } => {
            let mut input = Vec::new();
            if let Some(source) = prompt {
                // This envelope bound is stable when an old send receipt is replayed
                // against a daemon advertising a smaller per-message limit.
                let mut budget = environment_protocol::limits::MAX_MESSAGE_BYTES;
                for entry in source.input() {
                    let text = prompt_text(state, entry, budget).await?.ok_or_else(|| {
                        invalid(anyhow::anyhow!("prompt exceeds environment message size"))
                    })?;
                    budget -= text.len() as u64;
                    input.push(text);
                }
            }
            let bytes = command.encode(&input).map_err(invalid)?;
            let response = client
                .send_server(&SendServerParams {
                    instance_id,
                    operation_id: ServerOperationId::new(command.operation_id).map_err(invalid)?,
                    data: ServerMessage::new(ByteChunk::new(bytes)).map_err(invalid)?,
                })
                .await
                .map_err(client_activity_error)?;
            if response.outcome == ServerSendOutcome::Unknown {
                return Err(invalid(anyhow::anyhow!(
                    "external agent command delivery is unknown"
                )));
            }
        }
        ExternalTransportOperation::Stop => {
            match client.stop_server(&StopServerParams { instance_id }).await {
                // An unknown or expired instance has nothing left to stop.
                Err(error) if error.protocol_kind() == Some(ProtocolErrorKind::NotFound) => {}
                result => {
                    result.map_err(client_activity_error)?;
                }
            }
        }
    }
    Ok(None)
}

/// An installed agent works in the folders of the machine, so they have to be in place
/// before it starts. One that is not up to date does not stop it.
async fn wait_for_folders(
    gate: &FolderGate,
    environment_id: &environments::EnvironmentId,
) -> Result<(), ActivityError> {
    match gate.usable(environment_id).await.map_err(activity_error)? {
        FolderReadiness::Ready(folders) => {
            for outdated in &folders.outdated {
                tracing::warn!(%environment_id, "an installed agent starts although {outdated}");
            }
            Ok(())
        }
        // Tried again, as while the machine is not there.
        FolderReadiness::NotYet(reason) => Err(activity_error(anyhow::anyhow!(
            "the external agent cannot start yet: {reason}"
        ))),
        FolderReadiness::Never(reason) => Err(invalid(anyhow::anyhow!(
            "the external agent cannot start: {reason}"
        ))),
    }
}

/// How long a turn is held back for a folder that was never complete. With one more look
/// at the folders, it stays inside the deadline of the activity.
const TURN_PATIENCE: Duration = Duration::from_secs(25);

/// A turn of an agent that runs already starts with the latest files, like a command.
/// Returns why it cannot start, instead of an error, which would cost the agent its
/// process.
async fn wait_before_turn(
    gate: &FolderGate,
    environment_id: &environments::EnvironmentId,
) -> Result<Option<String>, ActivityError> {
    let started = Instant::now();
    loop {
        match gate.usable(environment_id).await.map_err(activity_error)? {
            FolderReadiness::Ready(folders) => {
                for outdated in &folders.outdated {
                    tracing::warn!(%environment_id, "a turn of an installed agent starts although {outdated}");
                }
                return Ok(None);
            }
            FolderReadiness::Never(reason) => return Ok(Some(reason)),
            FolderReadiness::NotYet(reason) if started.elapsed() >= TURN_PATIENCE => {
                return Ok(Some(reason));
            }
            FolderReadiness::NotYet(_) => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    }
}

pub(super) async fn prepare_steering(
    state: &ActivityState,
    request: temporal_workflow::ExternalSteeringRequest,
) -> Result<temporal_workflow::ExternalSteeringPreparation, ActivityError> {
    use temporal_workflow::ExternalSteeringPreparation::{AlreadyDelivered, Ready, Rejected};
    if let Some(receipt) = state
        .storage()
        .sessions
        .external_submission_event(&request.session_id, &request.submission_id)
        .await
        .map_err(session_store_failure)?
    {
        return Ok(
            match ExternalCodec
                .decode_event(&receipt.event)
                .map_err(invalid)?
            {
                ExternalEvent::SteeringAccepted { run_id, input, .. }
                    if run_id == request.run_id.as_u64() && input == request.input =>
                {
                    AlreadyDelivered
                }
                ExternalEvent::CommandDispatched {
                    run_id: Some(run_id),
                    steering_input: Some(input),
                    ..
                } if run_id == request.run_id.as_u64() && input == request.input => Rejected(
                    api::AgentApiError::operation_pending("external steering delivery is unknown"),
                ),
                _ => Rejected(api::AgentApiError::conflict(
                    "external submission ID already in use",
                )),
            },
        );
    }

    let client = client(state, &request.environment_id).await?;
    let limit = client
        .initialize_response()
        .limits
        .server
        .as_ref()
        .ok_or_else(|| invalid(anyhow::anyhow!("agent capabilities unavailable")))?
        .max_message_bytes;
    let mut budget = PromptBudget::new(&request.command, limit);
    for entry in &request.input {
        let size = text_block_size(state, entry, budget.remaining()).await?;
        if !size.is_some_and(|size| budget.try_reserve_input(size)) {
            return Ok(Rejected(api::AgentApiError::invalid_request(
                "steering exceeds the environment's agent message limit",
            )));
        }
    }
    Ok(Ready)
}

pub(super) async fn submission_matches(
    state: &ActivityState,
    request: temporal_workflow::ExternalSubmissionRequest,
) -> Result<Option<bool>, ActivityError> {
    let entry = state
        .storage()
        .sessions
        .external_submission_event(&request.session_id, &request.submission_id)
        .await
        .map_err(session_store_failure)?;
    let Some(entry) = entry else { return Ok(None) };
    match ExternalCodec.decode_event(&entry.event).map_err(invalid)? {
        ExternalEvent::RunAccepted {
            steering_target,
            source,
            notify_on_terminal,
            ..
        } => Ok(Some(
            steering_target == request.steering_target
                && source == request.source
                && notify_on_terminal == request.notify,
        )),
        _ => Ok(Some(false)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::context_refresh::changed_identity;
    use super::*;
    use crate::worker::{FakeLlm, FakeTools};
    use harness::storage::{
        DisplayNameSource, InMemoryBlobStore, InMemorySessionStore, SessionStore,
    };
    use std::sync::Arc;

    #[tokio::test(flavor = "current_thread")]
    async fn an_installed_agent_waits_for_the_connected_folders() {
        use crate::environments::workspaces::testing::ConnectedFolder;

        let folder = ConnectedFolder::new("machine").await;
        let gate = folder.gate();
        let id = environments::EnvironmentId::new("machine");
        let is_final = |error: &ActivityError| match error {
            ActivityError::Application(failure) => failure.is_non_retryable(),
            _ => false,
        };
        // Tried again until it is there.
        let early = wait_for_folders(&gate, &id).await.unwrap_err();
        assert!(!is_final(&early), "{early:?}");
        folder.stop("the folder is not empty").await;
        let stopped = wait_for_folders(&gate, &id).await.unwrap_err();
        assert!(is_final(&stopped), "{stopped:?}");
        folder.complete().await;
        wait_for_folders(&gate, &id).await.unwrap();
        // Without connected workspaces, there is nothing to wait for.
        wait_for_folders(&gate, &environments::EnvironmentId::new("another"))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_turn_waits_for_the_connected_folders_and_not_for_a_sync_that_never_comes() {
        use crate::environments::workspaces::testing::ConnectedFolder;

        let folder = ConnectedFolder::new("machine").await;
        let gate = folder.gate();
        let id = environments::EnvironmentId::new("machine");
        // It gets there while the turn waits.
        let (held, ()) = tokio::join!(wait_before_turn(&gate, &id), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            folder.complete().await;
        });
        assert_eq!(held.unwrap(), None);
        let asked = folder.requested().await;

        assert_eq!(wait_before_turn(&gate, &id).await.unwrap(), None);
        assert_eq!(folder.requested().await, asked, "nothing has changed");

        // Out of date, and nobody syncs: it asks, and the turn starts anyway.
        folder.change().await;
        assert_eq!(wait_before_turn(&gate, &id).await.unwrap(), None);
        assert!(folder.requested().await > asked);

        let blocked = ConnectedFolder::new("machine").await;
        blocked.stop("the folder is not empty").await;
        let reason = wait_before_turn(&blocked.gate(), &id).await.unwrap();
        assert!(reason.is_some_and(|reason| reason.contains("is not empty")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn external_identity_compares_the_rendered_snapshot() {
        let sessions = Arc::new(InMemorySessionStore::new());
        let blobs = Arc::new(InMemoryBlobStore::new());
        let state = ActivityState::new(
            sessions.clone(),
            blobs.clone(),
            Arc::new(FakeLlm::new(blobs.clone())),
            Arc::new(FakeTools::new(blobs)),
        );
        let session_id = harness::SessionId::new("external");
        sessions
            .create_session_with_engine(
                CreateSession {
                    session_id: session_id.clone(),
                    display_name: None,
                    display_name_source: None,
                    metadata: Default::default(),
                    origin: None,
                    delete_after_close_ms: None,
                    created_at_ms: 1,
                },
                SessionEngine::External,
            )
            .await
            .unwrap();
        let first = changed_identity(&state, &session_id, None)
            .await
            .unwrap()
            .unwrap();
        assert!(first.contains("Session ID: \"external\""));
        let previous = state
            .storage()
            .blobs
            .put_bytes(first.clone().into_bytes())
            .await
            .unwrap();
        let entry = harness::ContextEntryInput {
            kind: harness::ContextEntryKind::Catalog {
                title: "Session identity".into(),
            },
            content: harness::ContentRef::text(previous.clone()),
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        };
        let block = format!("Session identity:\n\n{first}");
        let limit = block.len() as u64;
        assert_eq!(prompt_text(&state, &entry, limit - 1).await.unwrap(), None);
        assert_eq!(
            prompt_text(&state, &entry, limit).await.unwrap(),
            Some(block)
        );
        sessions
            .set_session_metadata(
                &session_id,
                BTreeMap::from([("other".into(), "ignored".into())]),
            )
            .await
            .unwrap();
        assert_eq!(
            changed_identity(&state, &session_id, Some(&previous))
                .await
                .unwrap(),
            None
        );
        sessions
            .set_session_display_name(
                &session_id,
                Some("New name".into()),
                Some(DisplayNameSource::User),
            )
            .await
            .unwrap();
        let renamed = changed_identity(&state, &session_id, Some(&previous))
            .await
            .unwrap()
            .unwrap();
        assert!(renamed.contains("Name: \"New name\""));
        assert!(renamed.contains("Named by: user"));
    }
}
