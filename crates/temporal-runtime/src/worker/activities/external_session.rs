//! The environment connection and all native frame bytes stay in the activity.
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
    if descriptor.driver.as_str() != "acp" {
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
    if let Some(record) = store
        .load_session(&args.session_id)
        .await
        .map_err(session_store_failure)?
    {
        if record.engine != SessionEngine::External {
            return Err(invalid(anyhow::anyhow!(
                "session belongs to a different engine"
            )));
        }
        let page = store
            .read_after(ReadSessionEvents {
                session_id: args.session_id.clone(),
                after: None,
                limit: 1,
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
                && driver == "acp"
                && args
                    .working_directory
                    .as_ref()
                    .is_none_or(|want| want == &cwd)
                && record.head.as_ref() == Some(&entry.position)
            {
                return Ok(ExternalOpenResult {
                    head: entry.position.clone(),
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
            events: vec![
                opened
                    .uncommitted(request.observed_at_ms)
                    .map_err(invalid)?,
            ],
        },
    )
    .await?;
    let entry = result
        .entries
        .into_iter()
        .next()
        .ok_or_else(|| invalid(anyhow::anyhow!("missing session open receipt")))?;
    Ok(ExternalOpenResult {
        head: entry.position,
        cwd,
    })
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
                    let info = state
                        .storage()
                        .blobs
                        .stat_blob(&entry.content.content_ref)
                        .await
                        .map_err(activity_error)?;
                    budget = budget.checked_sub(info.byte_len).ok_or_else(|| {
                        invalid(anyhow::anyhow!("prompt exceeds environment message size"))
                    })?;
                    let bytes = state
                        .storage()
                        .blobs
                        .read_bytes(&entry.content.content_ref)
                        .await
                        .map_err(activity_error)?;
                    let text = String::from_utf8(bytes).map_err(invalid)?;
                    blocks.push(serde_json::json!({"type":"text","text":text}));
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
    let page = client
        .read_agent(&ReadAgentParams {
            instance_id: AgentInstanceId::new(&request.instance_id).map_err(invalid)?,
            after: request.cursor,
            // The workflow advances this cursor only after its raw CAS append.
            ack: Some(request.cursor),
            max_entries: ceiling.max_read_entries.min(64),
            wait_ms: limits.max_wait_ms.min(request.wait_ms),
            stderr_tail_bytes: 0,
        })
        .await
        .map_err(journal_error)?;
    capture(state.storage().blobs.as_ref(), request, page).await
}

// A page that fails sequence or message validation cannot be safely imported.
// Reconnect transient transports, but expose a malformed page to the controller.
fn journal_error(error: ClientError) -> ActivityError {
    match error {
        ClientError::Decode(_) | ClientError::InvalidMessage(_) => invalid(error),
        other => client_activity_error(other),
    }
}

async fn capture(
    blobs: &dyn harness::storage::BlobStore,
    request: ExternalImportRequest,
    page: environment_protocol::data::agent::ReadAgentResponse,
) -> Result<ExternalImportResult, ActivityError> {
    let mut result = ExternalImportResult {
        settled: false,
        driver: request.driver,
        cursor: request.cursor,
        events: vec![],
        commands: vec![],
        facts: vec![],
        lost: None,
    };
    let mut raw = Vec::new();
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
            AgentJournalEntry::Message { seq, data } => {
                // Split at a replay boundary or control frame. The suffix stays available
                // at envd while the controller commits and acts on this prefix.
                if let Some(restoring) = request.drain_replay {
                    replay = Some(restoring);
                    raw.extend_from_slice(data.as_bytes());
                    raw.push(b'\n');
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
                raw.extend_from_slice(data.as_bytes());
                raw.push(b'\n');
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
                        result.lost = Some(error.to_string());
                        break;
                    }
                }
            }
        }
    }
    if !raw.is_empty() {
        let through = result
            .events
            .first()
            .and_then(|e| {
                if let ExternalEvent::Gap { from, .. } = e {
                    Some(from - 1)
                } else {
                    None
                }
            })
            .unwrap_or(result.cursor);
        let batch_ref = blobs.put_bytes(raw).await.map_err(activity_error)?;
        result.events.insert(
            0,
            ExternalEvent::UpdatesImported {
                run_id: request.run_id,
                instance_id: request.instance_id,
                from: request.cursor + 1,
                through,
                batch_ref,
                driver: "acp-v1".into(),
                replay: replay.unwrap_or(false),
            },
        );
    }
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
    use harness::{
        external::acp::AcpDriver,
        storage::{BlobStore, InMemoryBlobStore},
    };

    use serde_json::{Value, json};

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

    async fn contents(blobs: &InMemoryBlobStore, event: &ExternalEvent) -> Vec<u8> {
        let ExternalEvent::UpdatesImported { batch_ref, .. } = event else {
            panic!("expected native batch")
        };
        blobs.read_bytes(batch_ref).await.unwrap()
    }

    #[tokio::test]
    async fn malformed_line_retains_the_valid_prefix_and_unmodified_native_bytes() {
        let blobs = InMemoryBlobStore::new();
        let mut valid = encoded(json!({
            "jsonrpc":"2.0",
            "method":"extension/notice",
            "params":{"note":"native private output"}
        }));
        // Byte-for-byte capture includes trailing whitespace.
        valid.push(b' ');
        let invalid = b"broken\xff";
        let result = capture(
            &blobs,
            request(AcpDriver::default()),
            page(
                vec![line(1, &valid), line(2, invalid), line(3, b"later")],
                3,
            ),
        )
        .await
        .unwrap();
        assert_eq!(result.cursor, 2);
        assert!(result.lost.is_some());
        assert_eq!(result.events.len(), 1);
        assert_eq!(
            contents(&blobs, &result.events[0]).await,
            [valid.as_slice(), b"\n", invalid, b"\n"].concat()
        );
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("native private output")
        );
    }

    #[tokio::test]
    async fn capture_flushes_a_native_prefix_before_the_explicit_gap() {
        let blobs = InMemoryBlobStore::new();
        let mut r = request(AcpDriver::default());
        r.drain_replay = Some(true);
        let gap = AgentJournalEntry::Gap {
            from: 2,
            through: 5,
            reason: AgentGapReason::Lost,
        };
        let result = capture(&blobs, r, page(vec![line(1, b"opaque"), gap], 5))
            .await
            .unwrap();
        assert_eq!(result.cursor, 5);
        assert!(matches!(
            result.events.as_slice(),
            [
                ExternalEvent::UpdatesImported {
                    from: 1,
                    through: 1,
                    replay: true,
                    ..
                },
                ExternalEvent::Gap {
                    from: 2,
                    through: 5,
                    ..
                }
            ]
        ));
        assert_eq!(contents(&blobs, &result.events[0]).await, b"opaque\n");
    }

    #[tokio::test]
    async fn restore_replay_and_its_completion_cannot_share_a_live_batch() {
        let blobs = InMemoryBlobStore::new();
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
            &blobs,
            request(driver),
            page(vec![line(1, &update), line(2, &done)], 2),
        )
        .await
        .unwrap();
        assert_eq!(ret.cursor, 1);
        assert!(matches!(
            ret.events.as_slice(),
            [ExternalEvent::UpdatesImported {
                from: 1,
                through: 1,
                replay: true,
                ..
            }]
        ));
        assert!(ret.facts.is_empty());
        let mut next = request(ret.driver);
        next.cursor = 1;
        let ret = capture(&blobs, next, page(vec![line(2, &done)], 2))
            .await
            .unwrap();
        assert_eq!(ret.cursor, 2);
        assert!(matches!(
            ret.events.as_slice(),
            [ExternalEvent::UpdatesImported {
                from: 2,
                through: 2,
                replay: false,
                ..
            }]
        ));
        assert!(matches!(
            ret.facts.as_slice(),
            [AcpFact::ConversationBound { restored: true, .. }]
        ));
    }
}
