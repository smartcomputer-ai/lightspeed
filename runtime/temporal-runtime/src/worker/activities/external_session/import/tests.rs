use super::*;
use environment_protocol::{
    bytes::ByteChunk,
    data::server::{ServerGapReason, ServerMessage},
};
use serde_json::{Value, json};

fn encoded(frame: Value) -> Vec<u8> {
    serde_json::to_vec(&frame).unwrap()
}

fn reader(driver: Option<AcpDriver>) -> Reader {
    Reader {
        driver,
        run_id: Some(9),
        replaying: false,
        instance_id: "generation".into(),
    }
}

fn line(seq: u64, data: &[u8]) -> ServerJournalEntry {
    ServerJournalEntry::Message {
        received_ms: 0,
        seq,
        data: ServerMessage::new(ByteChunk::new(data)).unwrap(),
    }
}

fn page(entries: Vec<ServerJournalEntry>, end: u64) -> ReadServerResponse {
    ReadServerResponse {
        entries,
        end,
        next: end,
        state: ServerInstanceState::Running {},
        stderr: None,
    }
}

fn read(reader: &mut Reader, cursor: u64, page: ReadServerResponse) -> Batch {
    let mut batch = Batch {
        through: cursor,
        ..Batch::default()
    };
    reader.read(page, &mut batch).unwrap();
    batch
}

fn observed(batch: &Batch) -> Vec<u64> {
    batch
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Observe { seq, .. } => Some(*seq),
            _ => None,
        })
        .collect()
}

fn bound_driver(load: Option<&str>) -> (AcpDriver, acp::AcpCommand) {
    let mut driver = AcpDriver::default();
    let init = driver.initialize().unwrap();
    driver
        .receive(&encoded(json!({
            "jsonrpc": "2.0", "id": init.frame["id"],
            "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true}},
        })))
        .unwrap();
    let open = driver.open("/work", load).unwrap();
    (driver, open)
}

fn update(session: &str, body: Value) -> Vec<u8> {
    encoded(json!({
        "jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": session, "update": body},
    }))
}

#[test]
fn malformed_line_stops_the_pump_and_keeps_native_bytes_out_of_the_stop() {
    let mut valid = encoded(json!({
        "jsonrpc":"2.0",
        "method":"extension/notice",
        "params":{"note":"native private output"}
    }));
    // Whitespace is valid transport data and must not enter workflow history.
    valid.push(b' ');
    let invalid = b"broken\xff";
    let mut reader = reader(Some(AcpDriver::default()));
    let batch = read(
        &mut reader,
        0,
        page(
            vec![line(1, &valid), line(2, invalid), line(3, b"later")],
            3,
        ),
    );
    assert_eq!(batch.through, 2);
    let stop = batch.stop.as_ref().unwrap();
    assert!(stop.lost.is_some() && stop.control.is_none() && !stop.settled);
    // The unreadable frame is consumed but never folded.
    assert_eq!(observed(&batch), [1]);
    assert!(
        !serde_json::to_string(stop)
            .unwrap()
            .contains("native private output")
    );
}

#[test]
fn content_frames_batch_and_a_control_frame_ends_the_batch_with_its_transition() {
    let (mut driver, open) = bound_driver(None);
    let bound = encoded(json!({
        "jsonrpc": "2.0", "id": open.frame["id"],
        "result": {"sessionId": "s", "configOptions": [{
            "type": "boolean", "id": "fast", "name": "Custom harness setting",
            "currentValue": false,
        }]},
    }));
    driver.receive(&bound).unwrap();
    let prompt = driver.prompt().unwrap();
    driver.clear_config_checkpoint();
    let message = update(
        "s",
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type":"text", "text": "hello"}}),
    );
    let ended = encoded(json!({
        "jsonrpc": "2.0", "id": prompt.frame["id"], "result": {"stopReason": "end_turn"},
    }));
    let mut reader = reader(Some(driver.clone()));
    let batch = read(
        &mut reader,
        4,
        page(
            vec![
                line(5, &message),
                line(6, &message),
                line(7, &ended),
                line(8, &message),
            ],
            8,
        ),
    );
    assert_eq!(batch.through, 7);
    assert_eq!(observed(&batch), [5, 6, 7]);
    let control = batch.stop.unwrap().control.unwrap();
    assert!(matches!(
        control.facts.as_slice(),
        [AcpFact::PromptEnded {
            cancelled: false,
            ..
        }]
    ));
    // Streamed text alone carries no catalog into history.
    assert!(
        !serde_json::to_string(&control.driver)
            .unwrap()
            .contains("Custom harness setting")
    );
    assert_eq!(reader.driver.as_ref(), Some(&control.driver));
}

#[test]
fn a_menu_change_is_a_control_frame_and_carries_an_explicit_clear() {
    let (mut driver, open) = bound_driver(None);
    driver
        .receive(&encoded(json!({
            "jsonrpc": "2.0", "id": open.frame["id"], "result": {"sessionId": "s"},
        })))
        .unwrap();
    driver.clear_config_checkpoint();
    let clear = update(
        "s",
        json!({"sessionUpdate":"config_option_update", "configOptions":[]}),
    );
    let mut reader = reader(Some(driver));
    let batch = read(&mut reader, 0, page(vec![line(1, &clear)], 1));
    let control = batch.stop.unwrap().control.unwrap();
    assert!(control.facts.is_empty() && control.commands.is_empty());
    let mut previous = AcpDriver::default();
    let mut cleared = control.driver;
    cleared.inherit_config_options(&mut previous);
    assert!(cleared.config_options().is_empty());
}

#[test]
fn restore_replay_is_not_imported_but_its_completion_is_a_control_frame() {
    let (driver, load) = bound_driver(Some("conversation"));
    let retained = update(
        "conversation",
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "retained history"}}),
    );
    let done = encoded(json!({"jsonrpc": "2.0", "id": load.frame["id"], "result": {}}));
    let mut reader = reader(Some(driver));
    let batch = read(
        &mut reader,
        0,
        page(vec![line(1, &retained), line(2, &done)], 2),
    );
    assert_eq!(batch.through, 2);
    assert_eq!(observed(&batch), [2]);
    assert!(matches!(
        batch.stop.unwrap().control.unwrap().facts.as_slice(),
        [AcpFact::ConversationBound { restored: true, .. }]
    ));
}

#[test]
fn a_gap_seals_open_items_and_is_recorded_before_the_stop() {
    let mut reader = reader(None);
    let gap = ServerJournalEntry::Gap {
        from: 2,
        through: 5,
        reason: ServerGapReason::Lost,
    };
    let batch = read(&mut reader, 0, page(vec![line(1, b"opaque"), gap], 5));
    assert_eq!(batch.through, 5);
    assert_eq!(batch.steps.last(), Some(&Step::SealAll));
    assert!(matches!(
        batch.gaps.as_slice(),
        [ExternalEvent::Gap {
            run_id: Some(9),
            from: 2,
            through: 5,
            ..
        }]
    ));
    assert!(batch.stop.unwrap().lost.is_some());
}

#[test]
fn a_drain_settles_only_at_the_end_of_an_ended_journal() {
    let mut drain = reader(None);
    let mut ended = page(vec![line(1, b"tail")], 2);
    ended.state = ServerInstanceState::Stopped {};
    assert!(read(&mut drain, 0, ended.clone()).stop.is_none());
    ended.end = 1;
    let batch = read(&mut drain, 0, ended);
    let stop = batch.stop.unwrap();
    assert!(stop.settled && stop.lost.is_some());
    // A drain of an instance that was restoring imports nothing.
    let mut replaying = reader(None);
    replaying.replaying = true;
    assert!(observed(&read(&mut replaying, 0, page(vec![line(1, b"x")], 1))).is_empty());
}

#[test]
fn a_pump_without_a_run_interprets_frames_but_imports_nothing() {
    let (driver, _) = bound_driver(None);
    let mut idle = reader(Some(driver));
    idle.run_id = None;
    let message = update(
        "s",
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type":"text", "text": "late"}}),
    );
    let batch = read(&mut idle, 0, page(vec![line(1, &message)], 1));
    assert!(observed(&batch).is_empty());
    assert_eq!(batch.through, 1);
}

#[test]
fn a_stored_stop_round_trips_with_the_checkpoint() {
    let saved = Checkpoint {
        run_id: Some(3),
        stop: Some(ExternalPumpStop {
            lost: Some("ended".into()),
            settled: true,
            control: None,
        }),
        ..Checkpoint::default()
    };
    let restored = checkpoint(serde_json::to_value(&saved).unwrap()).unwrap();
    assert_eq!(restored.stop, saved.stop);
    assert!(checkpoint(Value::Null).unwrap().stop.is_none());
}

/// A draft store that only answers where one import stands.
struct StoredCursor(u64);

#[async_trait::async_trait]
impl SessionDraftStore for StoredCursor {
    async fn begin_draft_attempt(
        &self,
        _: &SessionId,
        _: &harness::storage::DraftSource,
    ) -> Result<(), SessionStoreError> {
        unreachable!("the pump never writes native drafts")
    }
    async fn append_draft(
        &self,
        _: &SessionId,
        _: &harness::storage::DraftSource,
        _: DraftBlock,
    ) -> Result<(), SessionStoreError> {
        unreachable!("the pump never writes native drafts")
    }
    async fn draft_snapshot(
        &self,
        _: &SessionId,
    ) -> Result<harness::storage::DraftSnapshot, SessionStoreError> {
        unreachable!("the pump never reads the preview")
    }
    async fn external_import_state(
        &self,
        _: &SessionId,
        _: &str,
    ) -> Result<harness::storage::ExternalImportState, SessionStoreError> {
        Ok(harness::storage::ExternalImportState {
            cursor: self.0,
            ..Default::default()
        })
    }
    async fn commit_external_import(
        &self,
        _: &SessionId,
        _: ExternalImportCommit,
    ) -> Result<Option<SessionPosition>, SessionStoreError> {
        unreachable!("classification only reads the stored cursor")
    }
    async fn read_external_import_item(
        &self,
        _: &SessionId,
        _: &str,
        _: &str,
        _: u64,
        _: usize,
    ) -> Result<Vec<u8>, SessionStoreError> {
        unreachable!("classification only reads the stored cursor")
    }
}

fn non_retryable(error: &ActivityError) -> bool {
    matches!(error, ActivityError::Application(failure) if failure.is_non_retryable())
}

#[tokio::test]
async fn a_commit_another_attempt_overtook_is_retried_from_the_store() {
    let session = SessionId::new("external");
    let conflict = || SessionStoreError::DataRejected {
        message: "external import does not follow its checkpoint".into(),
    };
    let head_moved = || SessionStoreError::ExpectedHeadMismatch {
        session_id: session.clone(),
        expected: None,
        actual: Some(SessionPosition {
            seq: harness::EventSeq::new(4),
        }),
    };
    // Another attempt committed through 12 after this one started at 7.
    for error in [conflict(), head_moved()] {
        let failure = pump_commit_failure(&StoredCursor(12), &session, "i", 7, error).await;
        assert!(!non_retryable(&failure));
    }
    // Nothing else committed: the store refused this attempt's own page.
    for error in [conflict(), head_moved()] {
        let failure = pump_commit_failure(&StoredCursor(7), &session, "i", 7, error).await;
        assert!(non_retryable(&failure));
    }
    // A store outage stays retryable without a second read.
    let outage = SessionStoreError::Store {
        message: "connection reset".into(),
    };
    assert!(!non_retryable(
        &pump_commit_failure(&StoredCursor(7), &session, "i", 7, outage).await
    ));
}
