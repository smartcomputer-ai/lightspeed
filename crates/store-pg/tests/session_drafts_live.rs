use harness::{
    CoreAgentCodec, CoreAgentEvent, CoreAgentJoins, RunId, SessionId, TurnEvent, TurnId,
    UncommittedCoreAgentEvent, external::ExternalEvent, storage::*,
};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use store_pg::{PgStore, PgStoreConfig};
use uuid::Uuid;

async fn setup(engine: SessionEngine) -> (PgStore, SessionId) {
    let url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL").expect("source scripts/dev/env.sh");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .unwrap();
    PgStore::migrate(&pool).await.unwrap();
    let store = PgStore::new(pool, PgStoreConfig::new(Uuid::new_v4()));
    store.ensure_universe().await.unwrap();
    let id = SessionId::new("draft-test");
    store
        .create_session_with_engine(
            CreateSession {
                session_id: id.clone(),
                display_name: None,
                metadata: Default::default(),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 0,
            },
            engine,
        )
        .await
        .unwrap();
    (store, id)
}
fn text(id: &str, offset: u64, text: impl Into<String>) -> DraftBlock {
    DraftBlock {
        item_id: id.into(),
        offset,
        kind: DraftItemKind::Assistant,
        text: text.into(),
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL"]
async fn native_append_retries_supersession_and_durable_turn_retirement() {
    let (store, session) = setup(SessionEngine::Core).await;
    let source = DraftSource::Native {
        run_id: 1,
        turn_id: 2,
        attempt: 1,
    };
    let value = "猫".repeat(24_001);
    let (a, b) = tokio::join!(
        store.append_draft(&session, &source, text("reply", 0, &value)),
        store.append_draft(&session, &source, text("reply", 0, &value))
    );
    a.unwrap();
    b.unwrap();
    let snapshot = store.draft_snapshot(&session).await.unwrap();
    assert_eq!(snapshot.revision, 1);
    assert_eq!(snapshot.items.len(), 1);
    let item = &snapshot.items[0];
    assert_eq!(item.end_offset, value.len() as u64);
    assert_eq!(item.text, value[item.start_offset as usize..]);
    assert!(item.text.len() <= 65536);
    assert!(matches!(
        store
            .append_draft(&session, &source, text("reply", 0, "x"))
            .await,
        Err(SessionStoreError::DataRejected { .. })
    ));
    let retry = DraftSource::Native {
        run_id: 1,
        turn_id: 2,
        attempt: 2,
    };
    store.begin_draft_attempt(&session, &retry).await.unwrap();
    store
        .append_draft(&session, &source, text("reply", 0, "stale"))
        .await
        .unwrap();
    assert!(
        store
            .draft_snapshot(&session)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    store
        .append_draft(&session, &retry, text("reply", 0, "new"))
        .await
        .unwrap();
    let run_id = RunId::new(1);
    let turn_id = TurnId::new(2);
    let event = CoreAgentCodec
        .encode_uncommitted(&UncommittedCoreAgentEvent {
            observed_at_ms: 1,
            joins: CoreAgentJoins {
                run_id: Some(run_id),
                turn_id: Some(turn_id),
                ..Default::default()
            },
            event: CoreAgentEvent::Turn(TurnEvent::Cancelled { run_id, turn_id }),
        })
        .unwrap();
    store
        .append(AppendSessionEvents {
            session_id: session.clone(),
            expected_head: None,
            events: vec![event],
        })
        .await
        .unwrap();
    store
        .append_draft(&session, &retry, text("reply", 0, "late"))
        .await
        .unwrap();
    let after = store.draft_snapshot(&session).await.unwrap();
    assert_eq!(after.revision, 4);
    assert_eq!(after.head.unwrap().seq.as_u64(), 1);
    assert!(after.items.is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL"]
async fn external_page_atomically_advances_cursor_and_retires_display_and_staging() {
    let (store, session) = setup(SessionEngine::External).await;
    let binary = "a\u{0000}b".repeat(10_000);
    let mut private = text("raw", 0, &binary);
    private.kind = DraftItemKind::Native;
    let page = ExternalDraftPage {
        run_id: Some(4),
        instance_id: "i".into(),
        expected_cursor: 0,
        through: 11,
        finalized: false,
        expected_head: None,
        mutations: vec![
            DraftMutation::Append(text("reply", 0, "visible")),
            DraftMutation::Append(private),
        ],
        checkpoint: json!({"partial":true}),
        events: vec![],
    };
    store
        .apply_external_draft_page(&session, page.clone())
        .await
        .unwrap();
    store
        .apply_external_draft_page(&session, page.clone())
        .await
        .unwrap();
    let snapshot = store.draft_snapshot(&session).await.unwrap();
    assert_eq!(snapshot.revision, 1);
    assert!(snapshot.head.is_none());
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].text, "visible");
    assert_eq!(
        store
            .read_external_draft(&session, "i", "raw", 16000, 3000)
            .await
            .unwrap(),
        binary.as_bytes()[16000..19000]
    );
    let mut done = ExternalDraftPage {
        expected_cursor: 11,
        through: 11,
        finalized: true,
        mutations: vec![DraftMutation::Retire {
            item_id: "reply".into(),
        }],
        checkpoint: json!(null),
        events: vec![
            ExternalEvent::RunCompleted {
                run_id: 4,
                stop_reason: "end_turn".into(),
                output_ref: None,
            }
            .uncommitted(2)
            .unwrap(),
        ],
        ..page
    };
    // A dangling CAS ref rolls back draft removal and the checkpoint as well.
    let mut bad = done.clone();
    bad.events = vec![
        ExternalEvent::RunCompleted {
            run_id: 4,
            stop_reason: "end_turn".into(),
            output_ref: Some(harness::BlobRef::from_bytes(b"missing")),
        }
        .uncommitted(2)
        .unwrap(),
    ];
    assert!(matches!(
        store.apply_external_draft_page(&session, bad).await,
        Err(SessionStoreError::MissingBlobs { .. })
    ));
    assert_eq!(store.draft_snapshot(&session).await.unwrap(), snapshot);
    assert_eq!(
        store
            .external_draft_checkpoint(&session, "i")
            .await
            .unwrap()
            .state,
        json!({"partial":true})
    );
    let head = store
        .apply_external_draft_page(&session, done.clone())
        .await
        .unwrap();
    assert_eq!(head.as_ref().unwrap().seq.as_u64(), 1);
    assert_eq!(
        store
            .apply_external_draft_page(&session, done.clone())
            .await
            .unwrap(),
        head
    );
    assert!(
        store
            .draft_snapshot(&session)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert!(
        store
            .read_external_draft(&session, "i", "raw", 0, 1)
            .await
            .is_err()
    );
    done.expected_cursor = 8;
    done.expected_head = head.clone();
    assert!(matches!(
        store
            .apply_external_draft_page(&session, done.clone())
            .await,
        Err(SessionStoreError::DataRejected { .. })
    ));
    let next = store
        .append(AppendSessionEvents {
            session_id: session.clone(),
            expected_head: head,
            events: vec![
                ExternalEvent::RunStarted { run_id: 5 }
                    .uncommitted(3)
                    .unwrap(),
            ],
        })
        .await
        .unwrap()
        .entries
        .pop()
        .unwrap()
        .position;
    done.expected_cursor = 11;
    done.expected_head = Some(next);
    done.run_id = Some(5);
    done.mutations.clear();
    done.events = vec![
        ExternalEvent::RunCancelled { run_id: 5 }
            .uncommitted(4)
            .unwrap(),
    ];
    assert_eq!(
        store
            .apply_external_draft_page(&session, done)
            .await
            .unwrap()
            .unwrap()
            .seq
            .as_u64(),
        3
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL"]
async fn upgraded_journal_starts_at_its_last_committed_legacy_cursor() {
    let (store, session) = setup(SessionEngine::External).await;
    let reference = store.put_bytes(b"{}\n".to_vec()).await.unwrap();
    let events = [(1, 10), (11, 19)].map(|(from, through)| {
        ExternalEvent::UpdatesImported {
            run_id: Some(1),
            instance_id: "legacy".into(),
            from,
            through,
            batch_ref: reference.clone(),
            driver: "acp-v1".into(),
            replay: false,
        }
        .uncommitted(1)
        .unwrap()
    });
    let head = store
        .append(AppendSessionEvents {
            session_id: session.clone(),
            expected_head: None,
            events: events.into(),
        })
        .await
        .unwrap()
        .entries
        .pop()
        .unwrap()
        .position;
    let mut page = ExternalDraftPage {
        run_id: Some(1),
        instance_id: "legacy".into(),
        expected_cursor: 10,
        through: 20,
        finalized: false,
        expected_head: Some(head.clone()),
        mutations: vec![],
        checkpoint: json!(null),
        events: vec![],
    };
    assert!(matches!(
        store
            .apply_external_draft_page(&session, page.clone())
            .await,
        Err(SessionStoreError::DataRejected { .. })
    ));
    page.expected_cursor = 19;
    assert_eq!(
        store
            .apply_external_draft_page(&session, page)
            .await
            .unwrap(),
        Some(head)
    );
    assert_eq!(
        store
            .external_draft_checkpoint(&session, "legacy")
            .await
            .unwrap()
            .cursor,
        20
    );
}
