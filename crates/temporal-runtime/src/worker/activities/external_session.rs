//! The environment connection and all native frame bytes stay in the activity.
pub(super) mod semantic;

use std::time::Duration;

use super::{
    common::{activity_error, non_retryable_activity_error as invalid, session_store_failure},
    environment_jobs::{client_activity_error, usable_instance},
    state::ActivityState,
};
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    bytes::ByteChunk,
    data::agent::{
        AgentInstanceState, AgentJournalEntry, AgentMessage, AgentSendOutcome, ReadAgentParams,
        SendAgentParams, StartAgentParams, StopAgentParams,
    },
    ids::{AgentId, AgentInstanceId, AgentOperationId},
    paths::EnvironmentPath,
};
use harness::{
    EnvironmentId,
    external::{ExternalCodec, ExternalEvent, acp::AcpFact},
    storage::{CreateSession, ReadSessionEvents, SessionEngine, SessionStoreError},
};
use temporal_workflow::{
    AppendEventsRequest, ExternalImportRequest, ExternalImportResult, ExternalOpenRequest,
    ExternalOpenResult, ExternalTransportOperation, ExternalTransportRequest,
};
use temporalio_sdk::activities::ActivityError;

async fn client(state: &ActivityState, id: &EnvironmentId) -> Result<DataClient, ActivityError> {
    let deps = state
        .environment_jobs()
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
    let descriptor = client
        .initialize_response()
        .capabilities
        .agent
        .as_ref()
        .and_then(|c| c.agents.iter().find(|a| a.agent_id.as_str() == agent_id))
        .ok_or_else(|| {
            invalid(anyhow::anyhow!(
                "environment does not advertise agent {agent_id}"
            ))
        })?;
    if descriptor.driver.as_str() != crate::environments::ACP_DRIVER {
        return Err(invalid(anyhow::anyhow!(
            "unsupported external agent driver {}",
            descriptor.driver.as_str()
        )));
    }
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
        let page = store
            .read_after(ReadSessionEvents {
                session_id: args.session_id.clone(),
                after: None,
                limit: 2,
            })
            .await
            .map_err(session_store_failure)?;
        if let Some(entry) = page.entries.first() {
            if let ExternalEvent::Opened {
                environment_id,
                agent_id,
                cwd: Some(cwd),
                driver,
            } = ExternalCodec.decode_event(&entry.event).map_err(invalid)?
                && environment_id == args.environment_id.as_str()
                && agent_id == args.agent_id
                && driver == crate::environments::ACP_DRIVER
                && args
                    .working_directory
                    .as_ref()
                    .is_none_or(|want| want == &cwd)
                && page
                    .entries
                    .get(1)
                    .map(|entry| ExternalCodec.decode_event(&entry.event))
                    .transpose()
                    .map_err(invalid)?
                    == initial_config
                && record.head.as_ref() == page.entries.last().map(|entry| &entry.position)
            {
                return Ok(ExternalOpenResult {
                    head: record.head.expect("verified nonempty opening history"),
                    cwd,
                });
            }
            return Err(invalid(anyhow::anyhow!(
                "external session already has a different binding or history"
            )));
        }
    }
    let client = client(state, &args.environment_id).await?;
    require_agent(&client, &args.agent_id)?;
    let cwd = args
        .working_directory
        .unwrap_or_else(|| client.initialize_response().default_cwd.as_str().to_owned());
    EnvironmentPath::new(&cwd).map_err(invalid)?;
    if args.parent_session_id.is_none() {
        match store
            .create_session_with_engine(
                CreateSession {
                    session_id: args.session_id.clone(),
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
    let opened = ExternalEvent::Opened {
        environment_id: args.environment_id.to_string(),
        agent_id: args.agent_id,
        driver: "acp".into(),
        cwd: Some(cwd.clone()),
    };
    let result = super::storage::append_events(
        state.storage(),
        AppendEventsRequest {
            session_id: args.session_id,
            expected_head: None,
            events: std::iter::once(opened)
                .chain(initial_config)
                .map(|event| event.uncommitted(request.observed_at_ms).map_err(invalid))
                .collect::<Result<_, _>>()?,
        },
    )
    .await?;
    let entry = result
        .entries
        .into_iter()
        .next_back()
        .ok_or_else(|| invalid(anyhow::anyhow!("missing session open receipt")))?;
    Ok(ExternalOpenResult {
        head: entry.position,
        cwd,
    })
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
    Ok(Some(text))
}

fn acp_text_block(text: String) -> serde_json::Value {
    serde_json::json!({"type":"text","text":text})
}

/// Track bytes of the actual serialized ACP frame, including escaped text and JSON separators.
struct PromptBudget {
    remaining: u64,
    max_note_bytes: u64,
}

impl PromptBudget {
    fn new(mut frame: serde_json::Value, limit: u64) -> Result<Self, serde_json::Error> {
        frame["params"]["prompt"] = serde_json::json!([]);
        let remaining = limit.saturating_sub(serde_json::to_vec(&frame)?.len() as u64);
        // Each explicit prompt has at least one input block. An individually deliverable note
        // must coexist with at least the smallest such block and an array separator.
        let minimum_brief_size = serde_json::to_vec(&acp_text_block("x".into()))?.len() as u64;
        Ok(Self {
            remaining,
            max_note_bytes: remaining.saturating_sub(minimum_brief_size + 1),
        })
    }

    fn reserve_input(&mut self, block_size: u64, first: bool) {
        self.remaining = self
            .remaining
            .saturating_sub(block_size + u64::from(!first));
    }

    fn fit(&mut self, block_size: Option<u64>) -> NoteFit {
        let Some(size) = block_size.filter(|size| *size <= self.max_note_bytes) else {
            return NoteFit::Undeliverable;
        };
        match self.remaining.checked_sub(size + 1) {
            Some(rest) => {
                self.remaining = rest;
                NoteFit::Included
            }
            None => NoteFit::Deferred,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum NoteFit {
    Included,
    Deferred,
    Undeliverable,
}

async fn text_block_size(
    state: &ActivityState,
    entry: &harness::ContextEntryInput,
    max: u64,
) -> Result<Option<u64>, ActivityError> {
    let Some(text) = prompt_text(state, entry, max).await? else {
        return Ok(None);
    };
    Ok(Some(
        serde_json::to_vec(&acp_text_block(text))
            .map_err(invalid)?
            .len() as u64,
    ))
}

pub(super) async fn prompt_notes(
    state: &ActivityState,
    request: temporal_workflow::ExternalPromptNotesRequest,
) -> Result<temporal_workflow::ExternalPromptNotes, ActivityError> {
    let client = client(state, &request.environment_id).await?;
    let limit = client
        .initialize_response()
        .limits
        .agent
        .as_ref()
        .ok_or_else(|| invalid(anyhow::anyhow!("agent capabilities unavailable")))?
        .max_message_bytes;
    let mut budget = PromptBudget::new(request.command.frame, limit).map_err(invalid)?;
    for (index, entry) in request.source.input().iter().enumerate() {
        let size = text_block_size(state, entry, budget.remaining)
            .await?
            .unwrap_or(budget.remaining);
        budget.reserve_input(size, index == 0);
    }

    // Return references only, bounding the Temporal activity result even for many tiny notes.
    let notes = state
        .storage()
        .sessions
        .read_external_agent_messages(harness::storage::ReadSessionEventRange {
            session_id: request.session_id,
            after: harness::EventSeq::new(request.after),
            through: harness::EventSeq::new(request.through),
            limit: 512,
        })
        .await
        .map_err(session_store_failure)?;
    let mut dispatch = harness::external::ExternalAgentMessageDispatch {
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
        match budget.fit(text_block_size(state, &entry, budget.max_note_bytes).await?) {
            NoteFit::Included => entries.push(entry),
            NoteFit::Undeliverable => dispatch.undeliverable.push(seq),
            NoteFit::Deferred => break,
        }
        dispatch.through = seq;
    }
    dispatch.deferred = dispatch.through < request.through;
    Ok(temporal_workflow::ExternalPromptNotes { dispatch, entries })
}

pub(super) async fn transport(
    state: &ActivityState,
    request: ExternalTransportRequest,
) -> Result<(), ActivityError> {
    let client = client(state, &request.environment_id).await?;
    let instance_id = AgentInstanceId::new(request.instance_id).map_err(invalid)?;
    match request.operation {
        ExternalTransportOperation::Start { agent_id, cwd } => {
            require_agent(&client, &agent_id)?;
            let result = client
                .start_agent(&StartAgentParams {
                    agent_id: AgentId::new(agent_id).map_err(invalid)?,
                    instance_id,
                    cwd: Some(EnvironmentPath::new(cwd).map_err(invalid)?),
                })
                .await
                .map_err(client_activity_error)?;
            match result.state {
                AgentInstanceState::Running {} => {}
                AgentInstanceState::Starting {} => {
                    return Err(activity_error(anyhow::anyhow!(
                        "external agent is starting"
                    )));
                }
                state => {
                    return Err(invalid(anyhow::anyhow!(
                        "external agent launch ended: {state:?}"
                    )));
                }
            }
        }
        ExternalTransportOperation::Send {
            mut command,
            prompt,
        } => {
            if let Some(source) = prompt {
                let mut blocks = Vec::new();
                // This envelope bound is stable when an old send receipt is replayed
                // against a daemon advertising a smaller per-message limit.
                let mut budget = environment_protocol::limits::MAX_MESSAGE_BYTES;
                for entry in source.input() {
                    let text = prompt_text(state, entry, budget).await?.ok_or_else(|| {
                        invalid(anyhow::anyhow!("prompt exceeds environment message size"))
                    })?;
                    budget -= text.len() as u64;
                    blocks.push(acp_text_block(text));
                }
                command.frame["params"]["prompt"] = blocks.into();
            }
            let bytes = serde_json::to_vec(&command.frame).map_err(invalid)?;
            let response = client
                .send_agent(&SendAgentParams {
                    instance_id,
                    operation_id: AgentOperationId::new(command.operation_id).map_err(invalid)?,
                    data: AgentMessage::new(ByteChunk::new(bytes)).map_err(invalid)?,
                })
                .await
                .map_err(client_activity_error)?;
            if response.outcome == AgentSendOutcome::Unknown {
                return Err(invalid(anyhow::anyhow!(
                    "external agent command delivery is unknown"
                )));
            }
        }
        ExternalTransportOperation::Stop => {
            client
                .stop_agent(&StopAgentParams { instance_id })
                .await
                .map_err(client_activity_error)?;
        }
        ExternalTransportOperation::Ack { through } => {
            client
                .read_agent(&ReadAgentParams {
                    instance_id,
                    ack: Some(through),
                    after: through,
                    max_entries: 1,
                    wait_ms: 0,
                    stderr_tail_bytes: 0,
                })
                .await
                .map_err(client_activity_error)?;
        }
    }
    Ok(())
}

pub(super) async fn import(
    state: &ActivityState,
    request: ExternalImportRequest,
) -> Result<ExternalImportResult, ActivityError> {
    let client = client(state, &request.environment_id).await?;
    let limits = &client.initialize_response().limits;
    let ceiling = limits
        .agent
        .as_ref()
        .ok_or_else(|| invalid(anyhow::anyhow!("agent capabilities unavailable")))?;
    // Start the batching window only after the first journal wakeup. Control
    // frames end it immediately; a quiet long-running agent incurs no timer loop.
    let page_entries = ceiling.max_read_entries.min(64);
    let instance_id = AgentInstanceId::new(&request.instance_id).map_err(invalid)?;
    let mut params = ReadAgentParams {
        instance_id,
        after: request.cursor,
        ack: Some(request.cursor),
        max_entries: page_entries,
        wait_ms: limits.max_wait_ms.min(request.wait_ms),
        stderr_tail_bytes: 0,
    };
    let page = client.read_agent(&params).await.map_err(journal_error)?;
    let mut read = page.entries.len();
    let mut end = page.next;
    let mut result = capture(request.clone(), page)?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    while request.drain_replay.is_none()
        && result.cursor > request.cursor
        && result.cursor == end
        && read < page_entries as usize
        && result.lost.is_none()
        && result.facts.is_empty()
        && result.commands.is_empty()
    {
        let wait = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_millis() as u64;
        if wait == 0 || limits.max_wait_ms == 0 {
            break;
        }
        params.after = result.cursor;
        params.ack = None;
        params.max_entries = page_entries - read as u32;
        params.wait_ms = wait.min(limits.max_wait_ms);
        let page = client.read_agent(&params).await.map_err(journal_error)?;
        if page.entries.is_empty() {
            break;
        }
        read += page.entries.len();
        end = page.next;
        let next = capture(
            ExternalImportRequest {
                cursor: result.cursor,
                driver: result.driver.clone(),
                ..request.clone()
            },
            page,
        )?;
        if next.semantic_replay != result.semantic_replay {
            break;
        }
        result = next;
    }
    Ok(result)
}

// A page that fails sequence or message validation cannot be safely imported.
// Reconnect transient transports, but expose a malformed page to the controller.
fn journal_error(error: ClientError) -> ActivityError {
    match error {
        ClientError::Decode(_) | ClientError::InvalidMessage(_) => invalid(error),
        other => client_activity_error(other),
    }
}

fn capture(
    request: ExternalImportRequest,
    page: environment_protocol::data::agent::ReadAgentResponse,
) -> Result<ExternalImportResult, ActivityError> {
    let mut result = ExternalImportResult {
        settled: false,
        semantic_replay: None,
        visible_through: None,
        driver: request.driver,
        cursor: request.cursor,
        events: vec![],
        commands: vec![],
        facts: vec![],
        lost: None,
    };
    let mut replay = None;
    for entry in page.entries {
        match entry {
            AgentJournalEntry::Gap { from, through, .. } => {
                result.events.push(ExternalEvent::Gap {
                    run_id: request.run_id,
                    instance_id: request.instance_id.clone(),
                    from,
                    through,
                });
                result.lost = Some("external agent journal has a gap".into());
                result.cursor = through;
                break;
            }
            AgentJournalEntry::Message { seq, data, .. } => {
                // Split at a replay boundary or control frame. The suffix stays available
                // at envd while the controller commits and acts on this prefix.
                if let Some(restoring) = request.drain_replay {
                    replay = Some(restoring);
                    result.cursor = seq;
                    continue;
                }
                let mut next = result.driver.clone();
                let decoded = next.receive(data.as_bytes());
                let is_replay = decoded.as_ref().is_ok_and(|t| {
                    t.facts
                        .iter()
                        .any(|f| matches!(f, AcpFact::Update { replay: true }))
                });
                if replay.is_some_and(|r| r != is_replay) {
                    break;
                }
                replay = Some(is_replay);
                result.cursor = seq;
                match decoded {
                    Ok(t) => {
                        // The native frame can be several MiB. Only bounded control
                        // metadata may enter Temporal history or its continuation.
                        if (result.driver != next
                            || !t.commands.is_empty()
                            || t.facts.iter().any(|f| !matches!(f, AcpFact::Update { .. })))
                            && serde_json::to_vec(&(&next, &t)).map_err(invalid)?.len() > 256 * 1024
                        {
                            result.visible_through = Some(seq - 1);
                            result.lost =
                                Some("external agent control metadata exceeds 256 KiB".into());
                            break;
                        }
                        result.driver = next;
                        result.facts = t
                            .facts
                            .into_iter()
                            .filter(|f| !matches!(f, AcpFact::Update { .. }))
                            .collect();
                        result.commands = t.commands;
                        if !result.facts.is_empty() || !result.commands.is_empty() {
                            break;
                        }
                    }
                    Err(error) => {
                        result.visible_through = Some(seq - 1);
                        result.lost = Some(error.to_string());
                        break;
                    }
                }
            }
        }
    }
    result.semantic_replay = (result.cursor > request.cursor).then_some(replay.unwrap_or(false));
    if result.cursor == page.end
        && !matches!(
            page.state,
            AgentInstanceState::Running {}
                | AgentInstanceState::Starting {}
                | AgentInstanceState::Stopping {}
        )
    {
        result.settled = true;
        result
            .lost
            .get_or_insert_with(|| format!("external agent ended: {:?}", page.state));
    }
    Ok(result)
}

pub(super) async fn prepare_steering(
    state: &ActivityState,
    request: temporal_workflow::ExternalSteeringRequest,
) -> Result<temporal_workflow::ExternalSteeringPreparation, ActivityError> {
    use temporal_workflow::ExternalSteeringPreparation::{AlreadyDelivered, Ready, Rejected};
    if let Some(receipt) = state
        .storage()
        .sessions
        .external_submission_event(
            &request.session_id,
            &request.submission_id,
            Some(request.run_id),
        )
        .await
        .map_err(session_store_failure)?
    {
        let ExternalEvent::SteeringAccepted { input, .. } = ExternalCodec
            .decode_event(&receipt.event)
            .map_err(invalid)?
        else {
            return Err(invalid(anyhow::anyhow!(
                "unexpected external steering receipt"
            )));
        };
        return Ok(if input == request.input {
            AlreadyDelivered
        } else {
            Rejected(api::AgentApiError::conflict(
                "submission ID already belongs to different steering input",
            ))
        });
    }

    let client = client(state, &request.environment_id).await?;
    let limit = client
        .initialize_response()
        .limits
        .agent
        .as_ref()
        .ok_or_else(|| invalid(anyhow::anyhow!("agent capabilities unavailable")))?
        .max_message_bytes;
    let mut budget = PromptBudget::new(request.command.frame, limit)
        .map_err(invalid)?
        .remaining;
    for (index, entry) in request.input.iter().enumerate() {
        let size = text_block_size(state, entry, budget).await?;
        let Some(remaining) =
            size.and_then(|size| budget.checked_sub(size + u64::from(index != 0)))
        else {
            return Ok(Rejected(api::AgentApiError::invalid_request(
                "steering exceeds the environment's agent message limit",
            )));
        };
        budget = remaining;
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
        .external_run_submission(&request.session_id, &request.submission_id)
        .await
        .map_err(session_store_failure)?;
    let Some(entry) = entry else { return Ok(None) };
    match ExternalCodec.decode_event(&entry.event).map_err(invalid)? {
        ExternalEvent::RunAccepted {
            source,
            notify_on_terminal,
            ..
        } => Ok(Some(
            source == request.source && notify_on_terminal == request.notify,
        )),
        _ => Err(invalid(anyhow::anyhow!(
            "unexpected stored external submission event"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use environment_protocol::data::agent::{AgentGapReason, ReadAgentResponse};
    use harness::external::acp::AcpDriver;

    use serde_json::{Value, json};

    #[test]
    fn note_budget_matches_the_acp_frame_with_escaped_utf8_and_preserves_the_brief() {
        let brief = acp_text_block("explicit assignment".into());
        let note = acp_text_block("€\n\"agent\"".into());
        let frame = json!({"jsonrpc":"2.0","id":1,"method":"session/prompt",
            "params":{"sessionId":"s", "prompt":[note.clone(), brief.clone()]}});
        let exact = serde_json::to_vec(&frame).unwrap().len() as u64;
        let size = |block: &Value| serde_json::to_vec(block).unwrap().len() as u64;
        let mut full = PromptBudget::new(frame.clone(), exact - 1).unwrap();
        full.reserve_input(size(&brief), true);
        assert_eq!(full.fit(Some(size(&note))), NoteFit::Deferred);
        let mut room = PromptBudget::new(frame, exact).unwrap();
        room.reserve_input(size(&brief), true);
        assert_eq!(room.fit(Some(exact)), NoteFit::Undeliverable);
        assert_eq!(room.fit(Some(size(&note))), NoteFit::Included);
        assert_eq!(room.remaining, 0);
    }

    fn encoded(frame: Value) -> Vec<u8> {
        serde_json::to_vec(&frame).unwrap()
    }

    fn request(driver: AcpDriver) -> ExternalImportRequest {
        ExternalImportRequest {
            environment_id: EnvironmentId::new("env"),
            instance_id: "generation".into(),
            cursor: 0,
            run_id: Some(9),
            wait_ms: 0,
            drain_replay: None,
            driver,
        }
    }

    fn line(seq: u64, data: &[u8]) -> AgentJournalEntry {
        AgentJournalEntry::Message {
            received_ms: None,
            seq,
            data: AgentMessage::new(ByteChunk::new(data)).unwrap(),
        }
    }

    fn page(entries: Vec<AgentJournalEntry>, end: u64) -> ReadAgentResponse {
        ReadAgentResponse {
            entries,
            end,
            next: end,
            state: AgentInstanceState::Running {},
            stderr: None,
        }
    }

    #[test]
    fn malformed_line_reports_cursor_and_leaves_native_bytes_out_of_history() {
        let mut valid = encoded(json!({
            "jsonrpc":"2.0",
            "method":"extension/notice",
            "params":{"note":"native private output"}
        }));
        // Whitespace is valid transport data and must not enter workflow history.
        valid.push(b' ');
        let invalid = b"broken\xff";
        let result = capture(
            request(AcpDriver::default()),
            page(
                vec![line(1, &valid), line(2, invalid), line(3, b"later")],
                3,
            ),
        )
        .unwrap();
        assert_eq!(result.cursor, 2);
        assert!(result.lost.is_some());
        assert!(result.events.is_empty());
        assert_eq!(result.semantic_replay, Some(false));
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("native private output")
        );
    }

    #[test]
    fn journal_reads_carry_menu_changes_once_and_preserve_explicit_clears() {
        let update = |body: Value| {
            encoded(json!({
                "jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": "s", "update": body},
            }))
        };
        let mut driver = AcpDriver::default();
        let init = driver.initialize_with_config_options().unwrap();
        driver
            .receive(&encoded(json!({
                "jsonrpc": "2.0", "id": init.frame["id"],
                "result": {"protocolVersion": 1},
            })))
            .unwrap();
        let open = driver.open("/work", None).unwrap();
        driver
            .receive(&encoded(json!({
                "jsonrpc": "2.0", "id": open.frame["id"],
                "result": {"sessionId": "s", "configOptions": [{
                    "type": "boolean", "id": "fast", "name": "Custom harness setting",
                    "currentValue": false,
                }]},
            })))
            .unwrap();
        let mut checkpoint = driver.clone();
        checkpoint.clear_config_checkpoint();
        let mut request_data = request(checkpoint);
        assert!(
            !serde_json::to_string(&request_data)
                .unwrap()
                .contains("Custom harness setting")
        );
        let message = update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type":"text", "text": "hello"},
        }));
        let quiet = capture(request_data.clone(), page(vec![line(1, &message)], 1)).unwrap();
        assert!(
            !serde_json::to_string(&quiet)
                .unwrap()
                .contains("Custom harness setting")
        );
        request_data.cursor = quiet.cursor;
        let mut kept = quiet.driver;
        kept.inherit_config_options(&mut driver);
        assert_eq!(kept.config_options().len(), 1);
        let clear = update(json!({"sessionUpdate":"config_option_update", "configOptions":[]}));
        let cleared = capture(
            request_data,
            page(vec![line(2, &clear), line(3, &message)], 3),
        )
        .unwrap();
        assert!(cleared.lost.is_none());
        let mut cleared = cleared.driver;
        cleared.inherit_config_options(&mut kept);
        assert!(cleared.config_options().is_empty());
    }

    #[test]
    fn capture_reports_a_gap_after_the_replay_prefix() {
        let mut r = request(AcpDriver::default());
        r.drain_replay = Some(true);
        let gap = AgentJournalEntry::Gap {
            from: 2,
            through: 5,
            reason: AgentGapReason::Lost,
        };
        let result = capture(r, page(vec![line(1, b"opaque"), gap], 5)).unwrap();
        assert_eq!(result.cursor, 5);
        assert!(matches!(
            result.events.as_slice(),
            [ExternalEvent::Gap {
                from: 2,
                through: 5,
                ..
            }]
        ));
        assert_eq!(result.semantic_replay, Some(true));
    }

    #[test]
    fn restore_replay_and_its_completion_cannot_share_a_live_batch() {
        let mut driver = AcpDriver::default();
        let initialize = driver.initialize().unwrap();
        driver
            .receive(&encoded(json!({
                "jsonrpc": "2.0",
                "id": initialize.frame["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": {"loadSession": true}
                }
            })))
            .unwrap();
        let load = driver.open("/work", Some("conversation")).unwrap();
        let update = encoded(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "conversation",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "retained history"}
                }
            }
        }));
        let done = encoded(json!({
            "jsonrpc": "2.0",
            "id": load.frame["id"],
            "result": {}
        }));
        let ret = capture(
            request(driver),
            page(vec![line(1, &update), line(2, &done)], 2),
        )
        .unwrap();
        assert_eq!(ret.cursor, 1);
        assert!(ret.events.is_empty());
        assert_eq!(ret.semantic_replay, Some(true));
        assert!(ret.facts.is_empty());
        let mut next = request(ret.driver);
        next.cursor = 1;
        let ret = capture(next, page(vec![line(2, &done)], 2)).unwrap();
        assert_eq!(ret.cursor, 2);
        assert!(ret.events.is_empty());
        assert_eq!(ret.semantic_replay, Some(false));
        assert!(matches!(
            ret.facts.as_slice(),
            [AcpFact::ConversationBound { restored: true, .. }]
        ));
    }
}
