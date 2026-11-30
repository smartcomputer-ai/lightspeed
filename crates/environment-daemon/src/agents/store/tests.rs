use environment_protocol::{
    bytes::ByteChunk,
    data::agent::{AgentGapReason, AgentJournalEntry, AgentMessage, ReadAgentParams},
    error::{ErrorData, ProtocolErrorKind},
    ids::AgentId,
};
use tempfile::TempDir;

use super::*;

fn limits() -> AgentLimits {
    AgentLimits {
        max_message_bytes: 6,
        max_read_entries: 4,
        max_read_bytes: 6,
        max_unacknowledged_bytes: 7,
        max_stderr_bytes: 4,
        stop_grace_ms: 100,
        read_lease_ms: 1_000,
        record_retention_ms: RETENTION_MS,
        unread_retention_ms: UNREAD_RETENTION_MS,
    }
}

const RETENTION_MS: u64 = 60_000;
const UNREAD_RETENTION_MS: u64 = 600_000;

fn reopen(dir: &Path, limits: AgentLimits) -> anyhow::Result<AgentStore> {
    AgentStore::open(dir, limits)
}

fn start() -> StartAgentParams {
    StartAgentParams {
        agent_id: AgentId::new("peer").unwrap(),
        instance_id: AgentInstanceId::new("instance-1").unwrap(),
        cwd: None,
    }
}

fn line(data: &[u8]) -> AgentMessage {
    AgentMessage::new(ByteChunk::from(data)).unwrap()
}

fn read(id: &AgentInstanceId) -> ReadAgentParams {
    ReadAgentParams {
        instance_id: id.clone(),
        after: 0,
        ack: None,
        max_entries: 4,
        wait_ms: 0,
        stderr_tail_bytes: 0,
    }
}

async fn running(dir: &Path) -> (AgentStore, StartAgentParams) {
    let store = reopen(dir, limits()).unwrap();
    let request = start();
    assert_eq!(
        store.reserve_start(&request, true).await.unwrap(),
        StartReservation::New
    );
    store
        .set_state(&request.instance_id, AgentInstanceState::Running {})
        .await
        .unwrap();
    (store, request)
}

#[tokio::test(flavor = "current_thread")]
async fn reservations_and_receipts_survive_restart() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = &request.instance_id;
    let send = SendAgentParams {
        instance_id: id.clone(),
        operation_id: AgentOperationId::new("written").unwrap(),
        data: line(b"task"),
    };
    assert_eq!(
        store.reserve_send(&send, true).await.unwrap(),
        SendReservation::New
    );
    assert_eq!(
        store.reserve_send(&send, true).await.unwrap(),
        SendReservation::Pending
    );
    store
        .finish_send(id, &send.operation_id, AgentSendOutcome::Written)
        .await
        .unwrap();
    let pending = SendAgentParams {
        operation_id: AgentOperationId::new("pending").unwrap(),
        ..send.clone()
    };
    assert_eq!(
        store.reserve_send(&pending, true).await.unwrap(),
        SendReservation::New
    );
    assert!(store.append(id, line(b"done"), 42).await.unwrap());
    drop(store);

    let store = reopen(dir.path(), limits()).unwrap();
    assert_eq!(
        store.reserve_start(&request, false).await.unwrap(),
        StartReservation::Existing(AgentInstanceState::Interrupted {})
    );
    assert_eq!(
        store.reserve_send(&send, false).await.unwrap(),
        SendReservation::Recorded(AgentSendOutcome::Written)
    );
    assert_eq!(
        store.reserve_send(&pending, false).await.unwrap(),
        SendReservation::Recorded(AgentSendOutcome::Unknown)
    );
    let changed = SendAgentParams {
        data: line(b"other"),
        ..pending.clone()
    };
    assert_eq!(
        store.reserve_send(&changed, false).await.unwrap_err().data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::OperationIdInUse
        }
    );
    let different_start = StartAgentParams {
        agent_id: AgentId::new("another").unwrap(),
        ..request.clone()
    };
    assert_eq!(
        store
            .reserve_start(&different_start, false)
            .await
            .unwrap_err()
            .data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::AgentInstanceIdInUse
        }
    );
    let page = store.read(&read(id)).await.unwrap();
    assert_eq!(page.end, 1);
    assert_eq!(
        page.entries,
        vec![AgentJournalEntry::Message {
            seq: 1,
            received_ms: 42,
            data: line(b"done")
        }]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn ack_releases_backpressure_and_preserves_exact_bounded_diagnostics() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = &request.instance_id;
    assert!(store.append(id, line(b"123456"), 42).await.unwrap());
    assert!(!store.append(id, line(b""), 42).await.unwrap());
    let mut page = read(id);
    page.ack = Some(1);
    assert_eq!(
        store.read(&page).await.unwrap_err().kind(),
        ProtocolErrorKind::InvalidParams
    );
    assert!(!store.append(id, line(b""), 42).await.unwrap());
    page.after = 1;
    store.read(&page).await.unwrap();
    store.read(&page).await.unwrap();
    assert!(store.append(id, line(b"ab"), 42).await.unwrap());
    assert!(store.append(id, line(b"cd"), 42).await.unwrap());
    for bytes in [b"012345".as_slice(), b"6", b"78"] {
        store.append_stderr(id, bytes.to_vec()).await.unwrap();
    }

    drop(store);
    let store = reopen(dir.path(), limits()).unwrap();
    let params = ReadAgentParams {
        stderr_tail_bytes: 4,
        ..read(id)
    };
    let result = store.read(&params).await.unwrap();
    result.validate_for(&params, &limits()).unwrap();
    assert_eq!(
        result.entries[0],
        AgentJournalEntry::Gap {
            from: 1,
            through: 1,
            reason: AgentGapReason::Acknowledged
        }
    );
    let stderr = result.stderr.unwrap();
    assert_eq!(stderr.end, 9);
    assert_eq!(stderr.data.as_slice(), b"5678");
}

#[tokio::test(flavor = "current_thread")]
async fn failed_appends_roll_back_and_missing_ranges_are_explicit() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = &request.instance_id;
    // Fail between inserting a line and advancing its journal sequence.
    {
        let inner = store.0.lock().await;
        inner.connection.execute_batch("CREATE TRIGGER fail_head BEFORE UPDATE OF head ON agent_instances BEGIN SELECT RAISE(ABORT, 'injected failure'); END").unwrap();
    }
    assert_eq!(
        store.append(id, line(b"bad"), 42).await.unwrap_err().kind(),
        ProtocolErrorKind::Internal
    );
    store
        .0
        .lock()
        .await
        .connection
        .execute_batch("DROP TRIGGER fail_head")
        .unwrap();
    assert_eq!(store.read(&read(id)).await.unwrap().end, 0);
    for _ in 0..3 {
        assert!(store.append(id, line(b"x"), 42).await.unwrap());
    }
    store
        .0
        .lock()
        .await
        .connection
        .execute(
            "DELETE FROM agent_messages WHERE id=?1 AND seq=2",
            [id.as_str()],
        )
        .unwrap();
    let result = store.read(&read(id)).await.unwrap();
    assert_eq!(
        result.entries[1],
        AgentJournalEntry::Gap {
            from: 2,
            through: 2,
            reason: AgentGapReason::Lost
        }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn smaller_message_limit_must_still_serve_retained_entries() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = &request.instance_id;
    assert!(store.append(id, line(b"123456"), 42).await.unwrap());
    drop(store);
    let smaller = AgentLimits {
        max_message_bytes: 5,
        ..limits()
    };
    let refused = reopen(dir.path(), smaller.clone())
        .err()
        .expect("a retained message above the limit refuses the open");
    assert!(
        refused.to_string().contains("retained 6-byte message"),
        "{refused}"
    );
    let store = reopen(dir.path(), limits()).unwrap();
    store
        .read(&ReadAgentParams {
            after: 1,
            ack: Some(1),
            ..read(id)
        })
        .await
        .unwrap();
    drop(store);
    assert!(reopen(dir.path(), smaller).is_ok());
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_writers_share_one_operation_and_one_backlog_budget() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = &request.instance_id;
    let send = SendAgentParams {
        instance_id: id.clone(),
        operation_id: AgentOperationId::new("one-send").unwrap(),
        data: line(b"task"),
    };
    let (a, b) = tokio::join!(
        store.reserve_send(&send, true),
        store.reserve_send(&send, true)
    );
    assert!(matches!(
        (a.unwrap(), b.unwrap()),
        (SendReservation::New, SendReservation::Pending)
            | (SendReservation::Pending, SendReservation::New)
    ));

    let (a, b) = tokio::join!(
        store.append(id, line(b"one"), 42),
        store.append(id, line(b"two"), 42)
    );
    assert_ne!(
        a.unwrap(),
        b.unwrap(),
        "two four-byte frames exceed the seven-byte journal cap"
    );
    let page = store.read(&read(id)).await.unwrap();
    assert_eq!(page.end, 1);
    assert_eq!(page.entries.len(), 1);
}

fn expired(error: ProtocolError) -> bool {
    error.data
        == ErrorData::NotFound {
            reason: Some(NotFoundReason::Expired),
        }
}

/// Wall-clock time well past the retention of anything ended before now.
fn after_retention() -> i64 {
    now_ms() + RETENTION_MS as i64 + 1
}

#[tokio::test(flavor = "current_thread")]
async fn consumed_terminal_instances_expire_into_tombstones() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = &request.instance_id;
    let send = SendAgentParams {
        instance_id: id.clone(),
        operation_id: AgentOperationId::new("written").unwrap(),
        data: line(b"task"),
    };
    store.reserve_send(&send, true).await.unwrap();
    store
        .finish_send(id, &send.operation_id, AgentSendOutcome::Written)
        .await
        .unwrap();
    assert!(store.append(id, line(b"out"), 1).await.unwrap());
    store.append_stderr(id, b"warn".to_vec()).await.unwrap();
    assert_eq!(
        store.expire(after_retention()).await.unwrap(),
        0,
        "a live instance never expires"
    );
    store
        .set_state(id, AgentInstanceState::Stopped {})
        .await
        .unwrap();
    assert_eq!(
        store.expire(after_retention()).await.unwrap(),
        0,
        "an unread journal outlasts the record retention"
    );
    store
        .read(&ReadAgentParams {
            after: 1,
            ack: Some(1),
            ..read(id)
        })
        .await
        .unwrap();
    assert_eq!(
        store.expire(now_ms()).await.unwrap(),
        0,
        "the retention runs from the end of the instance"
    );
    assert_eq!(store.expire(after_retention()).await.unwrap(), 1);

    assert!(expired(store.state(id).await.unwrap_err()));
    assert!(expired(store.read(&read(id)).await.unwrap_err()));
    assert!(expired(store.reserve_send(&send, false).await.unwrap_err()));
    assert!(expired(
        store.reserve_start(&request, true).await.unwrap_err()
    ));
    let rows: i64 = store
        .0
        .lock()
        .await
        .connection
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agent_instances) + (SELECT COUNT(*) FROM agent_messages)
             + (SELECT COUNT(*) FROM agent_sends) + (SELECT COUNT(*) FROM agent_diagnostics)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
    drop(store);
    let reopened = reopen(dir.path(), limits()).unwrap();
    assert!(expired(
        reopened.reserve_start(&request, true).await.unwrap_err()
    ));
    let other = AgentInstanceId::new("never-started").unwrap();
    assert_eq!(
        reopened.state(&other).await.unwrap_err().data,
        ErrorData::NotFound { reason: None }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn unread_journals_expire_after_the_unread_retention_and_tombstones_are_forgotten() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = &request.instance_id;
    assert!(store.append(id, line(b"out"), 1).await.unwrap());
    store
        .set_state(id, AgentInstanceState::Stopped {})
        .await
        .unwrap();
    let ended = now_ms();
    assert_eq!(
        store
            .expire(ended + UNREAD_RETENTION_MS as i64 - 1_000)
            .await
            .unwrap(),
        0
    );
    let expired_at = ended + UNREAD_RETENTION_MS as i64 + 1_000;
    assert_eq!(store.expire(expired_at).await.unwrap(), 1);
    assert!(expired(store.state(id).await.unwrap_err()));

    let forgotten_at = expired_at + (TOMBSTONE_RETENTIONS * RETENTION_MS) as i64;
    store.expire(forgotten_at - 1).await.unwrap();
    assert!(expired(store.state(id).await.unwrap_err()));
    store.expire(forgotten_at).await.unwrap();
    assert_eq!(
        store.state(id).await.unwrap_err().data,
        ErrorData::NotFound { reason: None }
    );
    assert_eq!(
        store.reserve_start(&request, true).await.unwrap(),
        StartReservation::New,
        "a forgotten ID can start again"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn reading_a_settled_journal_through_its_end_allows_expiry_without_an_ack() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = &request.instance_id;
    // Each line costs its bytes plus one against the seven-byte backlog.
    assert!(store.append(id, line(b"one"), 1).await.unwrap());
    assert!(store.append(id, line(b"tw"), 2).await.unwrap());
    let partial = ReadAgentParams {
        max_entries: 1,
        ..read(id)
    };
    store.read(&partial).await.unwrap();
    store
        .set_state(id, AgentInstanceState::Interrupted {})
        .await
        .unwrap();
    store.read(&partial).await.unwrap();
    assert_eq!(
        store.expire(after_retention()).await.unwrap(),
        0,
        "a page short of the journal end does not drain it"
    );
    let page = store.read(&read(id)).await.unwrap();
    assert_eq!(page.next, page.end);
    assert_eq!(store.expire(after_retention()).await.unwrap(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn instances_interrupted_by_a_restart_record_their_end() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    drop(store);
    let store = reopen(dir.path(), limits()).unwrap();
    assert_eq!(
        store.state(&request.instance_id).await.unwrap(),
        AgentInstanceState::Interrupted {}
    );
    assert_eq!(store.expire(after_retention()).await.unwrap(), 1);
}
