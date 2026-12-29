use environment_protocol::{
    bytes::ByteChunk,
    data::server::{ReadServerParams, ServerGapReason, ServerJournalEntry, ServerMessage},
    error::{ErrorData, ProtocolErrorKind},
    ids::{ServerDriverId, ServerKey, ServerName},
};
use tempfile::TempDir;

use super::*;

fn limits() -> ServerLimits {
    ServerLimits {
        max_message_bytes: 6,
        max_read_entries: 4,
        max_read_bytes: 6,
        max_unacknowledged_bytes: 7,
        max_stderr_bytes: 4,
        stop_grace_ms: 100,
        read_lease_ms: 1_000,
        record_retention_ms: RETENTION_MS,
        unread_retention_ms: UNREAD_RETENTION_MS,
        max_idle_stop_ms: 60_000,
        timed_retention_ms: TIMED_RETENTION_MS,
    }
}

const RETENTION_MS: u64 = 60_000;
const UNREAD_RETENTION_MS: u64 = 600_000;
const TIMED_RETENTION_MS: u64 = 30_000;

fn reopen(dir: &Path, limits: ServerLimits) -> anyhow::Result<ServerStore> {
    ServerStore::open(dir, limits)
}

fn start() -> StartServerParams {
    StartServerParams::named(
        ServerDriverId::new("acp").unwrap(),
        ServerName::new("peer").unwrap(),
        ServerInstanceId::new("instance-1").unwrap(),
        None,
    )
}

fn named(request: &StartServerParams) -> &ServerInstanceId {
    match &request.instance {
        ServerInstanceSelection::Id { instance_id } => instance_id,
        ServerInstanceSelection::Key { .. } => panic!("a keyed start names no instance"),
    }
}

fn reserved(request: &StartServerParams) -> Reserved {
    Reserved {
        id: named(request).clone(),
        keyed: None,
        idle_stop_ms: None,
        release: request.release,
    }
}

fn line(data: &[u8]) -> ServerMessage {
    ServerMessage::new(ByteChunk::from(data)).unwrap()
}

fn read(id: &ServerInstanceId) -> ReadServerParams {
    ReadServerParams {
        instance_id: id.clone(),
        after: 0,
        ack: None,
        max_entries: 4,
        wait_ms: 0,
        stderr_tail_bytes: 0,
    }
}

async fn running(dir: &Path) -> (ServerStore, StartServerParams) {
    let store = reopen(dir, limits()).unwrap();
    let request = start();
    assert_eq!(
        store.reserve_start(&request, true, now_ms()).await.unwrap(),
        StartReservation::New(reserved(&request))
    );
    store
        .set_state(named(&request), ServerInstanceState::Running {})
        .await
        .unwrap();
    (store, request)
}

#[tokio::test(flavor = "current_thread")]
async fn reservations_and_receipts_survive_restart() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = named(&request);
    let send = SendServerParams {
        instance_id: id.clone(),
        operation_id: ServerOperationId::new("written").unwrap(),
        data: line(b"task"),
    };
    assert_eq!(
        store.reserve_send(&send, true).await.unwrap(),
        SendReservation::New { written_after: 0 }
    );
    assert_eq!(
        store.reserve_send(&send, true).await.unwrap(),
        SendReservation::Pending { written_after: 0 }
    );
    store
        .finish_send(id, &send.operation_id, ServerSendOutcome::Written)
        .await
        .unwrap();
    let pending = SendServerParams {
        operation_id: ServerOperationId::new("pending").unwrap(),
        ..send.clone()
    };
    assert!(store.append(id, line(b"done"), 42).await.unwrap());
    assert_eq!(
        store.reserve_send(&pending, true).await.unwrap(),
        SendReservation::New { written_after: 1 },
        "a receipt records the journal end its line was written after"
    );
    drop(store);

    let store = reopen(dir.path(), limits()).unwrap();
    assert_eq!(
        store
            .reserve_start(&request, false, now_ms())
            .await
            .unwrap(),
        StartReservation::Existing(reserved(&request), ServerInstanceState::Interrupted {})
    );
    assert_eq!(
        store.reserve_send(&send, false).await.unwrap(),
        SendReservation::Recorded {
            outcome: ServerSendOutcome::Written,
            written_after: 0,
            recorded_on: None
        }
    );
    assert_eq!(
        store.reserve_send(&pending, false).await.unwrap(),
        SendReservation::Recorded {
            outcome: ServerSendOutcome::Unknown,
            written_after: 1,
            recorded_on: None
        }
    );
    let changed = SendServerParams {
        data: line(b"other"),
        ..pending.clone()
    };
    assert_eq!(
        store.reserve_send(&changed, false).await.unwrap_err().data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::OperationIdInUse
        }
    );
    let different_start = StartServerParams {
        name: ServerName::new("another").unwrap(),
        ..request.clone()
    };
    assert_eq!(
        store
            .reserve_start(&different_start, false, now_ms())
            .await
            .unwrap_err()
            .data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::ServerInstanceIdInUse
        }
    );
    let page = store.read(&read(id)).await.unwrap();
    assert_eq!(page.end, 1);
    assert_eq!(
        page.entries,
        vec![ServerJournalEntry::Message {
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
    let id = named(&request);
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
    let params = ReadServerParams {
        stderr_tail_bytes: 4,
        ..read(id)
    };
    let result = store.read(&params).await.unwrap();
    result.validate_for(&params, &limits()).unwrap();
    assert_eq!(
        result.entries[0],
        ServerJournalEntry::Gap {
            from: 1,
            through: 1,
            reason: ServerGapReason::Acknowledged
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
    let id = named(&request);
    // Fail between inserting a line and advancing its journal sequence.
    {
        let inner = store.0.lock().await;
        inner.connection.execute_batch("CREATE TRIGGER fail_head BEFORE UPDATE OF head ON server_instances BEGIN SELECT RAISE(ABORT, 'injected failure'); END").unwrap();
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
            "DELETE FROM server_messages WHERE id=?1 AND seq=2",
            [id.as_str()],
        )
        .unwrap();
    let result = store.read(&read(id)).await.unwrap();
    assert_eq!(
        result.entries[1],
        ServerJournalEntry::Gap {
            from: 2,
            through: 2,
            reason: ServerGapReason::Lost
        }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn smaller_message_limit_must_still_serve_retained_entries() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = named(&request);
    assert!(store.append(id, line(b"123456"), 42).await.unwrap());
    drop(store);
    let smaller = ServerLimits {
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
        .read(&ReadServerParams {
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
    let id = named(&request);
    let send = SendServerParams {
        instance_id: id.clone(),
        operation_id: ServerOperationId::new("one-send").unwrap(),
        data: line(b"task"),
    };
    let (a, b) = tokio::join!(
        store.reserve_send(&send, true),
        store.reserve_send(&send, true)
    );
    assert!(matches!(
        (a.unwrap(), b.unwrap()),
        (SendReservation::New { .. }, SendReservation::Pending { .. })
            | (SendReservation::Pending { .. }, SendReservation::New { .. })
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
    let id = named(&request);
    let send = SendServerParams {
        instance_id: id.clone(),
        operation_id: ServerOperationId::new("written").unwrap(),
        data: line(b"task"),
    };
    store.reserve_send(&send, true).await.unwrap();
    store
        .finish_send(id, &send.operation_id, ServerSendOutcome::Written)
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
        .set_state(id, ServerInstanceState::Stopped {})
        .await
        .unwrap();
    assert_eq!(
        store.expire(after_retention()).await.unwrap(),
        0,
        "an unread journal outlasts the record retention"
    );
    store
        .read(&ReadServerParams {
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
        store
            .reserve_start(&request, true, now_ms())
            .await
            .unwrap_err()
    ));
    let rows: i64 = store
        .0
        .lock()
        .await
        .connection
        .query_row(
            "SELECT (SELECT COUNT(*) FROM server_instances) + (SELECT COUNT(*) FROM server_messages)
             + (SELECT COUNT(*) FROM server_sends) + (SELECT COUNT(*) FROM server_diagnostics)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
    drop(store);
    let reopened = reopen(dir.path(), limits()).unwrap();
    assert!(expired(
        reopened
            .reserve_start(&request, true, now_ms())
            .await
            .unwrap_err()
    ));
    let other = ServerInstanceId::new("never-started").unwrap();
    assert_eq!(
        reopened.state(&other).await.unwrap_err().data,
        ErrorData::NotFound { reason: None }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn unread_journals_expire_after_the_unread_retention_and_tombstones_are_forgotten() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = named(&request);
    assert!(store.append(id, line(b"out"), 1).await.unwrap());
    store
        .set_state(id, ServerInstanceState::Stopped {})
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
        store.reserve_start(&request, true, now_ms()).await.unwrap(),
        StartReservation::New(reserved(&request)),
        "a forgotten ID can start again"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn reading_a_settled_journal_through_its_end_allows_expiry_without_an_ack() {
    let dir = TempDir::new().unwrap();
    let (store, request) = running(dir.path()).await;
    let id = named(&request);
    // Each line costs its bytes plus one against the seven-byte backlog.
    assert!(store.append(id, line(b"one"), 1).await.unwrap());
    assert!(store.append(id, line(b"tw"), 2).await.unwrap());
    let partial = ReadServerParams {
        max_entries: 1,
        ..read(id)
    };
    store.read(&partial).await.unwrap();
    store
        .set_state(id, ServerInstanceState::Interrupted {})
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
        store.state(named(&request)).await.unwrap(),
        ServerInstanceState::Interrupted {}
    );
    assert_eq!(store.expire(after_retention()).await.unwrap(), 1);
}

fn keyed_start(key: &str, start_id: &str) -> StartServerParams {
    StartServerParams {
        driver: ServerDriverId::new("mcp").unwrap(),
        name: ServerName::new("browser").unwrap(),
        instance: ServerInstanceSelection::Key {
            reuse_only: false,
            key: ServerKey::new(key).unwrap(),
            start_id: ServerOperationId::new(start_id).unwrap(),
            idle_stop_ms: 1_000,
        },
        release: JournalRelease::Timed,
        cwd: None,
        env: Default::default(),
        secret_env: Default::default(),
        secret_files: None,
    }
}

/// Reserve a keyed start and move a new instance to running.
async fn keyed(store: &ServerStore, key: &str, start_id: &str, now_ms: i64) -> (bool, Reserved) {
    match store
        .reserve_start(&keyed_start(key, start_id), true, now_ms)
        .await
        .unwrap()
    {
        StartReservation::New(reserved) => {
            store
                .set_state(&reserved.id, ServerInstanceState::Running {})
                .await
                .unwrap();
            (true, reserved)
        }
        StartReservation::Existing(reserved, state) => {
            assert_eq!(state, ServerInstanceState::Running {});
            (false, reserved)
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn reuse_only_never_reserves_a_generation() {
    let dir = TempDir::new().unwrap();
    let store = reopen(dir.path(), limits()).unwrap();
    let mut probe = keyed_start("session", "probe");
    let ServerInstanceSelection::Key { reuse_only, .. } = &mut probe.instance else {
        unreachable!()
    };
    *reuse_only = true;
    assert!(matches!(
        store
            .reserve_start(&probe, false, 1)
            .await
            .unwrap_err()
            .data,
        ErrorData::NotFound {
            reason: Some(NotFoundReason::UnknownServer)
        }
    ));
    for generation in 1..=2 {
        assert!(matches!(
            store.reserve_start(&probe, true, 1).await.unwrap_err().data,
            ErrorData::NotFound { reason: None }
        ));
        let (created, live) = keyed(&store, "session", "launch", 2).await;
        assert!(created);
        assert_eq!(live.keyed.as_ref().unwrap().generation, generation);
        assert_eq!(
            store.reserve_start(&probe, true, 3).await.unwrap(),
            StartReservation::Existing(live.clone(), ServerInstanceState::Running {})
        );
        store
            .set_state(&live.id, ServerInstanceState::Stopped {})
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_key_shares_its_live_instance_and_counts_generations_once_it_ends() {
    let dir = TempDir::new().unwrap();
    let store = reopen(dir.path(), limits()).unwrap();
    let (created, first) = keyed(&store, "session-1", "call-1", 1).await;
    assert!(created);
    let instance = first.keyed.clone().unwrap();
    assert_eq!(instance.generation, 1);
    assert_eq!(instance.started_by.as_str(), "call-1");
    assert_eq!(first.idle_stop_ms, Some(1_000));

    // Another caller, and a retry of the first, get the same instance and
    // learn which start created it.
    for start_id in ["call-2", "call-1"] {
        let (created, shared) = keyed(&store, "session-1", start_id, 2).await;
        assert!(!created);
        assert_eq!(shared, first);
    }
    let (created, other_key) = keyed(&store, "session-2", "call-3", 3).await;
    assert!(created);
    assert_ne!(other_key.id, first.id);
    assert_eq!(other_key.keyed.unwrap().generation, 1);

    store
        .set_state(&first.id, ServerInstanceState::Stopped {})
        .await
        .unwrap();
    let (created, second) = keyed(&store, "session-1", "call-4", 4).await;
    assert!(created, "an ended generation is never handed out again");
    let instance = second.keyed.unwrap();
    assert_ne!(instance.instance_id, first.id);
    assert_eq!(instance.generation, 2);
    assert_eq!(instance.started_by.as_str(), "call-4");

    // An instance left live by a daemon that died ends at the next open.
    drop(store);
    let store = reopen(dir.path(), limits()).unwrap();
    let (created, third) = keyed(&store, "session-1", "call-5", 5).await;
    assert!(created);
    assert_eq!(third.keyed.unwrap().generation, 3);
}

#[tokio::test(flavor = "current_thread")]
async fn keyed_starts_are_bounded_and_keep_one_release_mode() {
    let dir = TempDir::new().unwrap();
    let store = reopen(dir.path(), limits()).unwrap();
    for (idle_stop_ms, kind) in [
        (0, ProtocolErrorKind::InvalidParams),
        (60_001, ProtocolErrorKind::InvalidParams),
    ] {
        let mut request = keyed_start("session-1", "call-1");
        let ServerInstanceSelection::Key {
            idle_stop_ms: window,
            ..
        } = &mut request.instance
        else {
            unreachable!()
        };
        *window = idle_stop_ms;
        assert_eq!(
            store
                .reserve_start(&request, true, 1)
                .await
                .unwrap_err()
                .kind(),
            kind,
            "{idle_stop_ms}"
        );
    }
    assert_eq!(
        store
            .reserve_start(&keyed_start("session-1", "call-1"), false, 1)
            .await
            .unwrap_err()
            .data,
        ErrorData::NotFound {
            reason: Some(NotFoundReason::UnknownServer)
        }
    );
    keyed(&store, "session-1", "call-1", 1).await;
    let other_mode = StartServerParams {
        release: JournalRelease::Acknowledged,
        ..keyed_start("session-1", "call-2")
    };
    assert_eq!(
        store
            .reserve_start(&other_mode, true, 2)
            .await
            .unwrap_err()
            .kind(),
        ProtocolErrorKind::InvalidParams
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_send_repeated_on_a_later_generation_answers_from_the_earlier_receipt() {
    let dir = TempDir::new().unwrap();
    let store = reopen(dir.path(), limits()).unwrap();
    let (_, first) = keyed(&store, "session-1", "call-1", 1).await;
    assert!(store.append(&first.id, line(b"hello"), 1).await.unwrap());
    let send = |instance: &ServerInstanceId, data: &[u8]| SendServerParams {
        instance_id: instance.clone(),
        operation_id: ServerOperationId::new("call-1").unwrap(),
        data: line(data),
    };
    assert_eq!(
        store
            .reserve_send(&send(&first.id, b"click"), true)
            .await
            .unwrap(),
        SendReservation::New { written_after: 1 }
    );
    store
        .finish_send(
            &first.id,
            &ServerOperationId::new("call-1").unwrap(),
            ServerSendOutcome::Written,
        )
        .await
        .unwrap();
    store
        .set_state(
            &first.id,
            ServerInstanceState::Exited {
                exit: environment_protocol::data::exec::ExitStatus::Code { code: 1 },
            },
        )
        .await
        .unwrap();
    let (_, second) = keyed(&store, "session-1", "call-1", 2).await;

    // The retry addresses the new process and is not written to it.
    assert_eq!(
        store
            .reserve_send(&send(&second.id, b"click"), true)
            .await
            .unwrap(),
        SendReservation::Recorded {
            outcome: ServerSendOutcome::Written,
            written_after: 1,
            recorded_on: Some(first.id.clone()),
        }
    );
    assert_eq!(
        store
            .reserve_send(&send(&second.id, b"other"), true)
            .await
            .unwrap_err()
            .data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::OperationIdInUse
        }
    );
    // Another key's operations are its own.
    let (_, other_key) = keyed(&store, "session-2", "call-9", 3).await;
    assert_eq!(
        store
            .reserve_send(&send(&other_key.id, b"click"), true)
            .await
            .unwrap(),
        SendReservation::New { written_after: 0 }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_timed_journal_releases_by_age_and_takes_no_acknowledgement() {
    let dir = TempDir::new().unwrap();
    let store = reopen(dir.path(), limits()).unwrap();
    let (_, reserved) = keyed(&store, "session-1", "call-1", 1).await;
    let id = &reserved.id;
    assert!(store.append(id, line(b"123456"), 1).await.unwrap());
    assert!(
        !store.append(id, line(b""), 2).await.unwrap(),
        "a full journal holds the next line"
    );
    let page = store.read(&read(id)).await.unwrap();
    assert_eq!(
        page.entries.len(),
        1,
        "an entry inside the retention is readable"
    );
    assert_eq!(
        store
            .read(&ReadServerParams {
                after: 1,
                ack: Some(1),
                ..read(id)
            })
            .await
            .unwrap_err()
            .kind(),
        ProtocolErrorKind::InvalidParams
    );

    // Age the entry past the retention instead of waiting for it.
    store
        .0
        .lock()
        .await
        .connection
        .execute(
            "UPDATE server_messages SET written_ms = written_ms - ?1",
            [TIMED_RETENTION_MS as i64 + 1],
        )
        .unwrap();
    assert!(
        store.append(id, line(b"ab"), 3).await.unwrap(),
        "time freed the journal without a reader"
    );
    let page = store.read(&read(id)).await.unwrap();
    page.validate_for(&read(id), &limits()).unwrap();
    assert_eq!(
        page.entries,
        vec![
            ServerJournalEntry::Gap {
                from: 1,
                through: 1,
                reason: ServerGapReason::Expired
            },
            ServerJournalEntry::Message {
                seq: 2,
                received_ms: 3,
                data: line(b"ab")
            }
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_key_is_forgotten_with_its_last_instance_and_tombstone() {
    let dir = TempDir::new().unwrap();
    let store = reopen(dir.path(), limits()).unwrap();
    let (_, first) = keyed(&store, "session-1", "call-1", 1).await;
    store
        .set_state(&first.id, ServerInstanceState::Stopped {})
        .await
        .unwrap();
    let ended = now_ms();
    let expired_at = ended + RETENTION_MS as i64 + 1_000;
    assert_eq!(store.expire(expired_at).await.unwrap(), 1);
    let (_, second) = keyed(&store, "session-1", "call-2", expired_at).await;
    assert_eq!(
        second.keyed.unwrap().generation,
        2,
        "the key counts on while a tombstone remembers its instance"
    );
    store
        .set_state(&second.id, ServerInstanceState::Stopped {})
        .await
        .unwrap();
    let forgotten_at =
        now_ms() + ((TOMBSTONE_RETENTIONS + 1) * RETENTION_MS) as i64 + 2_000 + expired_at;
    store.expire(forgotten_at).await.unwrap();
    store.expire(forgotten_at * 2).await.unwrap();
    let (created, fresh) = keyed(&store, "session-1", "call-3", forgotten_at * 2).await;
    assert!(created);
    assert_eq!(fresh.keyed.unwrap().generation, 1);
}
