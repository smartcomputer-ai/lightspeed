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
                display_name_source: None,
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

async fn cleanup(store: &PgStore) {
    store_pg::delete_universe(store.pool(), store.config().universe_id)
        .await
        .expect("delete draft test universe");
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
    cleanup(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL"]
async fn native_preview_write_gives_way_to_a_held_session_lock() {
    let (store, session) = setup(SessionEngine::Core).await;
    let source = DraftSource::Native {
        run_id: 1,
        turn_id: 1,
        attempt: 1,
    };
    store
        .append_draft(&session, &source, text("reply", 0, "kept"))
        .await
        .unwrap();
    let before = store.draft_snapshot(&session).await.unwrap();
    let show_lock_timeout = async || -> String {
        sqlx::query_scalar("SHOW lock_timeout")
            .fetch_one(store.pool())
            .await
            .unwrap()
    };
    let default_lock_timeout = show_lock_timeout().await;

    // A durable append holds the session row for longer than a preview write
    // waits for its lock.
    let mut holder = store.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM sessions WHERE universe_id = $1 AND session_id = $2 FOR UPDATE")
        .bind(store.config().universe_id)
        .bind(session.as_str())
        .execute(&mut *holder)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let refused = store
        .append_draft(&session, &source, text("reply", 4, " more"))
        .await
        .expect_err("a preview write must not queue behind the session lock");
    let waited = started.elapsed();
    assert!(
        matches!(&refused, SessionStoreError::Store { message } if message.contains("lock timeout")),
        "unexpected refusal {refused:?}"
    );
    assert!(
        waited >= std::time::Duration::from_millis(1900)
            && waited < std::time::Duration::from_secs(5),
        "preview write waited {waited:?} for the session lock"
    );
    holder.rollback().await.unwrap();

    // The refused write changed nothing, and the timeouts stayed local to it.
    assert_eq!(store.draft_snapshot(&session).await.unwrap(), before);
    for _ in 0..5 {
        assert_eq!(show_lock_timeout().await, default_lock_timeout);
    }
    store
        .append_draft(&session, &source, text("reply", 4, " more"))
        .await
        .expect("an uncontended preview write succeeds");
    let after = store.draft_snapshot(&session).await.unwrap();
    assert_eq!(after.items.len(), 1);
    assert_eq!(after.items[0].text, "kept more");
    cleanup(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL"]
async fn external_import_commits_atomically_and_survives_an_emptied_preview() {
    let (store, session) = setup(SessionEngine::External).await;
    let binary = "a\u{0000}b".repeat(10_000);
    let mut private = text("raw", 0, &binary);
    private.kind = DraftItemKind::Native;
    let page = ExternalImportCommit {
        run_id: Some(4),
        instance_id: "i".into(),
        expected_cursor: 0,
        through: 11,
        sealed: false,
        expected_head: None,
        mutations: vec![
            DraftMutation::Append(text("reply", 0, "visible")),
            DraftMutation::Append(private),
        ],
        state: json!({"partial":true}),
        events: vec![],
    };
    store
        .commit_external_import(&session, page.clone())
        .await
        .unwrap();
    // A retried commit returns its first result.
    store
        .commit_external_import(&session, page.clone())
        .await
        .unwrap();
    let snapshot = store.draft_snapshot(&session).await.unwrap();
    assert_eq!(snapshot.revision, 1);
    assert!(snapshot.head.is_none());
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].text, "visible");
    assert_eq!(
        store
            .read_external_import_item(&session, "i", "raw", 16000, 3000)
            .await
            .unwrap(),
        binary.as_bytes()[16000..19000]
    );

    // The preview is disposable: emptying it loses no import content, and
    // the next page continues the item while the preview skips it.
    sqlx::query("DELETE FROM session_draft_items WHERE universe_id = $1")
        .bind(store.config().universe_id)
        .execute(store.pool())
        .await
        .unwrap();
    let more = ExternalImportCommit {
        expected_cursor: 11,
        through: 12,
        mutations: vec![DraftMutation::Append(text("reply", 7, " more"))],
        ..page.clone()
    };
    store.commit_external_import(&session, more).await.unwrap();
    assert_eq!(
        store
            .read_external_import_item(&session, "i", "reply", 0, 64)
            .await
            .unwrap(),
        b"visible more"
    );
    assert!(
        store
            .draft_snapshot(&session)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let imported = store.external_import_state(&session, "i").await.unwrap();
    assert_eq!(imported.cursor, 12);
    assert_eq!(imported.state, json!({"partial":true}));

    let mut sealed = ExternalImportCommit {
        expected_cursor: 12,
        through: 12,
        sealed: true,
        mutations: vec![
            DraftMutation::Retire {
                item_id: "reply".into(),
            },
            DraftMutation::Retire {
                item_id: "raw".into(),
            },
        ],
        state: json!(null),
        events: vec![
            ExternalEvent::RunCompleted {
                run_id: 4,
                stop_reason: "end_turn".into(),
                output_ref: None,
            }
            .uncommitted(2)
            .unwrap(),
        ],
        ..page.clone()
    };
    // A dangling CAS ref rolls back the import state as well.
    let mut bad = sealed.clone();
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
        store.commit_external_import(&session, bad).await,
        Err(SessionStoreError::MissingBlobs { .. })
    ));
    assert_eq!(
        store
            .external_import_state(&session, "i")
            .await
            .unwrap()
            .state,
        json!({"partial":true})
    );
    let head = store
        .commit_external_import(&session, sealed.clone())
        .await
        .unwrap();
    assert_eq!(head.as_ref().unwrap().seq.as_u64(), 1);
    assert_eq!(
        store
            .commit_external_import(&session, sealed.clone())
            .await
            .unwrap(),
        head
    );
    assert!(
        store
            .read_external_import_item(&session, "i", "raw", 0, 1)
            .await
            .is_err()
    );
    sealed.expected_cursor = 8;
    sealed.expected_head = head.clone();
    assert!(matches!(
        store.commit_external_import(&session, sealed).await,
        Err(SessionStoreError::DataRejected { .. })
    ));

    // A new process's first commit drops its predecessor's import.
    let next = ExternalImportCommit {
        run_id: Some(5),
        instance_id: "j".into(),
        expected_cursor: 0,
        through: 3,
        sealed: false,
        expected_head: head,
        mutations: vec![],
        state: json!(null),
        events: vec![],
    };
    store.commit_external_import(&session, next).await.unwrap();
    assert_eq!(
        store
            .external_import_state(&session, "i")
            .await
            .unwrap()
            .cursor,
        0
    );
    assert_eq!(
        store
            .external_import_state(&session, "j")
            .await
            .unwrap()
            .cursor,
        3
    );
    cleanup(&store).await;
}
